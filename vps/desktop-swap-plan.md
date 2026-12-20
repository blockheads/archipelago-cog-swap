# ACS Desktop and ACS Dedicated implementation plan

**Implemented for a separate pilot.** [Setup and recovery](DEDICATED.md). Anyone with the room code can generate or swap on a compatible desktop. ACS Dedicated runs Archipelago MultiServer, stores three files and safely changes which version is live. The current deployment stays in place until a separate pilot passes.

**First milestone passed.** The [package test](../tests/session.rs) generates a fresh game, copies the three files below, deletes the generating workspace and previews on another desktop using those files and a compatible AP installation.

**Feasibility.** A local ZIP rehearsal with the current three YAMLs preserved 25 checks and produced a 3.55 MB package. The production protocol has since passed a separate loopback handoff and restart drill. [See the trial results and limits](#validation-results).

| Component | Responsibilities |
|---|---|
| **ACS Desktop** for Windows and Linux | One app for playing and managing the room. Read YAMLs, review custom worlds, run generation and Cog-Swap, validate results, assemble the ZIP and install the selected player's files. |
| **ACS Dedicated** on Linux | Authenticate the room code, stream files, prevent competing writes, start and stop MultiServer, keep backups and recover interrupted replacements. The service treats the ZIP as bytes. |

There is no permanent desktop host, desktop replication, host election or separate administrator code. The desktop running a job stays online through confirmation. Other players can be offline. Local hosting remains an option for groups without a VPS.

## What players see

* **Join and play.** Paste the room code, select a name and click **Play**. ACS installs shared dependencies and the selected slot's files. **Game files** opens the local folder for manual sharing. The game password remains separate. Playing requires no generator setup.
* **Join mid-game.** Drop a YAML, review the pending roster, click **Preview changes**, then **Apply swap**. Anyone with a compatible installation can finish the swap. The app shows missing dependencies before interrupting play.
* **Start fresh.** Everyone drops a YAML. One person clicks **Generate**. Replacing an existing game requires explicit confirmation and an automatic backup. The current game stays online during generation and upload.
* **Return later.** ACS notices the new game version and syncs it. Players reconnect to the same address. A returning player needs no additional swap. Some of the newcomer's progression items may be in someone else's world.

## One package, three files

| Room file | Contents | When it changes |
|---|---|---|
| `current.archipelago` | The playable, cleaned world | Generate, swap or restore |
| `current.apsave` | Authoritative progress written by MultiServer | During play, on clean shutdown and on replacement |
| `session.zip` | Everything ACS needs to reproduce the game, review pending changes and serve player files | Roster edits, generation, swap or restore |

Keep the save outside the ZIP so an autosave never rewrites the archive. Backups contain a consistent copy of all three. Credentials, the room identity, revision counters and a small recovery record stay on the server outside those files.

### Desktop-owned ZIP format

| Entry | Purpose |
|---|---|
| `manifest.json` | Format version, world digest, ACS engine and AP versions, file sizes and hashes, active slot-to-file assignments, and a digest of the active content |
| `session_meta.json` | Original numeric generator seed, public seed name, slot history and settings required by the engine |
| `Players/` | Exact YAMLs for the active game, preserving names and ordering |
| `inputs/` | Approved APWorlds, required game data and portable generation settings |
| `patches/` | Original per-slot patches, mod ZIPs and companions, preserving subfolders |
| `pending/` | Proposed additions, replacements, removals and unapproved dependency uploads. Only the desktop interprets them. |

An empty room starts with a draft archive and no live world. The first generation creates the live trio. Never include credentials, a machine's full configuration, base games, ROMs, local saves, generator executables, or the temporary swap helper. Keep raw Archipelago output and spoilers in a private folder on the generating PC for manual recovery. The desktop must capture unusual files before the swap workspace is deleted. They will be unavailable to other PCs until shared or added to the supported package format.

The engine needs actual prior patches. It compares the contents of ZIP entries while ignoring volatile timestamps and preserves the exact original bytes for continuing players. A digest alone cannot do that.

### Submitting YAMLs without a server-side inbox

1. Desktop reads the current archive and its **revision**, edits only `pending/` and sends a replacement ZIP conditional on that revision. The service writes to a temporary file, checks length and digest, then atomically replaces the archive. Retain the previous valid copy for recovery.
2. If two people submit at once, the second write receives a conflict. Desktop reloads, reapplies a non-conflicting edit and retries. Identical retries are harmless. Two different edits to the same slot require review.
3. Every accepted archive write advances the revision. Only a successful generation, swap or restore advances the **game version**. A pending edit invalidates a preview without kicking players or reinstalling their files. A normal autosave advances neither counter.
4. Dedicated records the active content digest supplied at the last game commit. Only a full game commit can change that value. The desktop checks the downloaded active contents against it before installing files or starting a job. A mismatch stops installation and offers recovery. Once the swap succeeds, reviewed changes become active in the new ZIP.

**Bandwidth.** Transfer the whole ZIP on a cache miss or edit. Ordinary play checks only the game version until it changes. This keeps the server simple and costs bandwidth on roster edits. A 3.55 MB archive takes about 2.8 seconds per upload at 10 Mbit/s before protocol overhead. Measure slow connections and large mod packs in the pilot. If this dominates downtime, add byte-range transfers against the same opaque archive.

**Trust.** Every code holder can read the entire archive, including YAMLs, and can request the world and save. Slot selection determines which files ACS installs. Use this design for a trusted group. Require local consent before executing any new or changed APWorld. A leaked code requires rotation for the room.

## Replacing a game safely

```mermaid
sequenceDiagram
    participant D as ACS Desktop
    participant V as ACS Dedicated
    participant G as MultiServer
    D->>V: Get version, ZIP, world and snapshot of save
    D->>D: Verify inputs and preview while play continues
    D->>V: Confirm swap at reviewed revision
    V->>V: Reserve one job and record recovery state
    V->>G: Stop and flush final save
    V->>V: Back up the complete room
    V-->>D: Job ID, deadline and final save with digest
    D->>D: Recompute and verify against final save
    alt Complete upload for the current job
        D->>V: Stage three files and request commit
        V->>G: Start the candidate behind a connection gate
        alt Startup verified
            V-->>D: Publish version and receipt, reopen play
        else Startup failed
            V->>G: Restore backup and restart previous game
        end
    else Cancelled, expired or incomplete
        V->>G: Restart previous game with final save
    end
```

**Before stopping anything.** Dedicated serves a consistent preview snapshot. Retry if an autosave changes mid-copy. Desktop checks the package format, available space, versions, required assets and the exact roster. It extracts into a fresh workspace, rejecting unsafe paths, links, duplicate names, oversized contents and hash mismatches. Run the existing dry run and display joiners, departures and game changes. Reject stale revisions before stopping the game.

**At confirmation.** Grant one expiring write reservation per room. Save the recovery record before stopping MultiServer. A swap always recalculates against its final flushed save. A player may have made a check after preview. The desktop verifies continuing players' locations, received-item order, slot identities, patch compatibility and completion logic. If any check fails, abort the job. For a fresh game, compute and stage first, then reserve the reviewed revision and back up the old game's final state.

**At commit.** Accept only the current job ID, expected revision and final-save digest for a swap. Stage a complete, size-limited trio under server-chosen names. Stream and verify every transfer. Desktop checks the full proposed roster before upload. Keep the game port closed to players during a candidate startup check so nobody can make progress on a rejected version. Verify the expected seed in MultiServer's `RoomInfo` response. Publish a single durable version pointer and receipt before admitting players. A restore reuses this path and gets a fresh game version. A failed first generation returns the room to its draft state.

**On failure.** An independent VPS timer expires abandoned jobs even after the desktop disconnects. Reject late packets, restore the last complete trio and restart the previous game with its final progress. A server restart consults the durable record. Once a commit is durable, a lost acknowledgement must be resolved by querying the job ID. Never replay a swap blindly. Keep a last-known-good backup outside the room code's deletion permissions.

Dedicated verifies transfers and startup. It never opens the ZIP or executes uploaded worlds as part of ACS. A trusted desktop is responsible for game logic. A bad actor with the code could intentionally replace a game. Keep the service isolated and limit the protocol to fixed room operations. Storage credentials and shell access stay off players' PCs.

## Build order and acceptance tests

| Step | Work | Pass condition |
|---|---|---|
| 1. Package round trip | Add a desktop package module beside [pack.rs](../rust/pack.rs). Reuse [artifact routing](../engine/acs_engine/artifacts.py) and [swap validation](../engine/acs_engine/rebalance.py). | A clean workspace can reproduce a preview from the trio and a matching AP install. Missing patches, a mixed world and ZIP, and malformed entries fail before any live change. |
| 2. Minimal room service | Extend [peer.rs](../rust/peer.rs) with authenticated status, streaming reads, conditional draft writes, job reservation, stage, commit, abort and job lookup. Replace role checks for this mode in [managed.rs](../rust/managed.rs). | Wrong codes fail. Two simultaneous drops retain both changes or show a conflict. No stale preview or second writer can stop the game. |
| 3. Safe deployment | Reuse shutdown, journal and recovery in [room.py](room.py). Replace the VPS generator call with the desktop handoff. Update [backup export](pull_backup.py) to copy the exact trio. | Kill the desktop at every stage, fill the disk, interrupt uploads, restart Dedicated and force a bad startup. Each case leaves one playable revision with the last check intact. Retry a lost receipt and restore a complete backup. |
| 4. Desktop experience | Wire [room_ui.rs](../rust/room_ui.rs), [gui.rs](../rust/gui.rs) and [sync.rs](../rust/sync.rs) to one room screen. Keep the generator and dependency checks on Desktop. Remove role prompts and the VPS generator RAM setting in this mode. | A player can join without Python setup for ACS, send a YAML, see the roster, preview locally on a prepared PC, confirm, reconnect and open the correct files. |
| 5. Separate pilot | Build a headless Dedicated service without the generator or GUI. Test Linux and Windows desktops over the internet on a separate room code and port. | Two different PCs perform successive swaps. Check real games, measured outage, upload time, RAM and backup growth. Disable the first PC and ensure the second can take over. Prove rollback before changing the main room. |

**Rollout.** Leave the live room and credentials untouched during the pilot. Use a fresh compatible game. Before any switch, verify an independent backup and a restore drill. Avoid running two writable servers with the same room identity. Keep the current service available for rollback.

## Validation results

### Implemented Desktop and Dedicated rehearsal

The [network probe](../tests/validate_dedicated.py) used a new temporary room, the production iroh transport and a real Linux MultiServer on loopback. The server installation had no generator. The test submitted the three YAMLs concurrently and shared only the selected dependencies. The fourth slot added Simpsons Hit and Run. A fresh desktop then added a fifth player using ChecksFinder.

* The wrong code failed. Both concurrent writers retained their submissions. The generating workspace was deleted. The remaining desktops had separate settings, AP runtimes and caches.
* The test interrupted the desktop and Dedicated after the final save and restarted Dedicated. It verified all 25 checks, including a check after preview. A successful swap preserved the original players' item order and patches. The fourth player checked a location and reconnected. Four clients installed only their own slot files.
* With the first two workspaces gone, a third desktop successfully previewed and applied the second swap. All four previous players retained their checks and received items. A restore of the previous three-player game published a new version and preserved the original progress.
* The [controller tests](test_dedicated.py) cover abandoned jobs, expiry, disk errors, bad startup, receipt loss, slow uploads and concurrent saves. The [transport test](test_transport.py) also exercises wrong-seed rollback and discarding pending changes from a restored backup with simulated AP binaries.

| Observation on Linux with AP 0.6.8 | Seed 1234, debug | Seed 2026, release |
|---|---:|---:|
| Generate through receipt and refresh | 5.94 s | 5.33 s |
| First swap including repeat preflight and refresh | 10.20 s | 9.67 s |
| First and second swap gate closures | 6.26 / 6.46 s | 5.96 / 6.08 s |
| Restore gate closure | 2.45 s | 2.23 s |
| Four-player ZIP | 3,194,498 bytes | 3,194,676 bytes |
| Server time to receive and sync that ZIP | 0.083 s | 0.011 s |
| Backup bytes after interruption, two swaps and restore | 13,069,402 | 13,070,551 |

The release run sampled peak resident memory from Linux `VmHWM` after restore. The controller reported 27,084 KiB, transport 19,296 KiB and the running MultiServer 197,056 KiB. These are separate process readings. The transfer measurement excludes connection setup and desktop preparation. Neither observation predicts VPS requirements on the internet.

The Windows GNU release binary also read the room and synced one player's patch under Wine using the simulated AP fixture. The tunneled Windows build subsequently connected to the permanent draft on the VPS under Wine.

### Internet pilot

An isolated service on the VPS now accepts authenticated game tunnels. A Linux desktop generated a temporary ChecksFinder game through the public iroh connection. A password-authenticated player made a check. A second run previewed and applied a swap, verified the original check after reconnect and connected the new player. The desktop pulled the VPS backup over SSH and verified all three checksums. The temporary service and its files were removed. The persistent pilot started in draft mode with a different identity. The original managed game remained online.

#### Live game test on 2026-12-20

A disposable VPS room ran the deployed Dedicated build and Archipelago 0.6.8. Separate Linux profiles used the public iroh connection. The initial Pokémon XD, SM64 Romhack and Forbidden Memories slots used real player YAMLs with automated Archipelago protocol clients. The generating workspace was removed before the first swap.

| Operation | Desktop elapsed | Game unavailable | Existing progress verified after reconnect |
|---|---:|---:|---|
| Add Simpsons Hit and Run | 33.81 s | 20.78 s | 25 checks, including one after preview, and 25 received items |
| Add Factorio | 23.98 s | 13.94 s | 30 checks and 43 received items |
| Restore four, five, then four players | 9.78–11.87 s | 4.72–5.97 s | Four players had 30 checks and 43 items. Five had 32 checks and 45 items. |

* In Simpsons, triggering the DMV camera gag awarded the Pickup Truck. Relaunching the game after adding Factorio restored that reward. Existing patches matched byte for byte across both swaps.
* The generated Factorio mod failed on Steam 2.1.25. The same ZIP worked on a 2.0.72 headless server with Space Age disabled. Completing two technologies through the game console sent Bart Checkered Flag after reconnect and Knight Boat during live play. The Simpsons client applied both items.
* Both ACS watchers synced the second swap. They received SIGTERM during the first restore test. After relaunch, the same two processes synced two more restores automatically. Each restore matched the expected save, item order, placements and patches. The temporary service recorded zero restarts. Its room occupied 20 MiB including backups at the end of the test.

The permanent pilot remained a draft. No existing room was migrated. Separate native Windows and Linux PCs, the three original emulators and recovery of the intended live game remain untested in this rehearsal.

### Repeat the network rehearsal

Use the same trusted Linux AP 0.6.8 and three-YAML private snapshot described below. This probe requires Python 3.10+, PyYAML, websockets 16 and `setpriv` with `--pdeathsig`. The optional interruption kills only the temporary test processes. The probe uses the named Star Revenge JSON in that fixture.

```sh
cargo build --release --locked --bin acs
cargo build --release --locked -p acs-dedicated
PYTHONPATH=engine python3 tests/validate_dedicated.py \
    --acs target/release/acs --transport target/release/acs-dedicated \
    --ap "$ACS_TEST_AP_ROOT" --snapshot "$ACS_SNAPSHOT" \
    --seed 2026 --interrupt --successive
```

### ZIP transfer experiment

A separate, temporary variant of the local rehearsal used seed 1234. At each handoff it copied the world and save separately, compressed the YAMLs, metadata, patches and approved dependencies into one ZIP, then rebuilt a clean directory from it. Its small manifest carried a world digest and per-entry hashes. The second desktop got its custom worlds and game data from the archive. The installed AP runtime stayed local.

| Observation | Result |
|---|---|
| Active three-player archive | 3,546,052 bytes |
| Four-player archive after the swap | 3,549,175 bytes |
| ZIP paired with the previous world | Rejected by the experiment's digest check |
| Missing prior Pokémon XD patch | Preview rejected by the engine |
| Fourth player | Connected, completed a check and reconnected |
| Original players | All 25 checked locations retained their rewards and item order |
| Player file sync after both workspaces were removed | Four clients got the correct slot files through existing ACS sync |

This tested the proposed file boundary with local copies. It used a simplified manifest and inserted the fourth YAML directly into the test roster. The newer package test and network rehearsal above exercise pending edits, conditional writes, the job API and archive-aware installation. The original repeatable script below uses folder copies.

### Original three-seed rehearsal

The [rehearsal](../tests/validate_desktop_swap.py) used the installed Linux ACS 0.2.12-vps.1, Archipelago 0.6.8, and a private copy of the room's three YAMLs and approved dependencies. Each trial started a fresh Pokémon XD, SM64 Romhack and Forbidden Memories multiworld. The fourth slot was Simpsons Hit and Run.

| Seed | Generate | Preview | Final swap calculation | Stop to new server response | Highest desktop job RSS |
|---|---:|---:|---:|---:|---:|
| 1234 | 3.34 s | 3.63 s | 4.01 s | 6.04 s | 211.4 MiB |
| 2026 | 3.74 s | 4.10 s | 3.67 s | 5.64 s | 212.0 MiB |
| 424242 | 3.52 s | 4.63 s | 3.70 s | 5.63 s | 212.5 MiB |

Each trial deleted the first desktop's working folder after copying the session. A second desktop prepared the swap using the room files and its own matching AP installation. A real MultiServer received 24 location checks through simulated WebSocket clients. The clients sent one more check after preview and disconnected before the final swap.

* All 25 completed locations kept their rewards. All three original slots retained both saved item streams and saw the same ordered items on reconnect.
* The fourth slot connected, completed a check and retained it across reconnect and server shutdown. Across the seeds, 73 to 79 of its progression-flagged items were placed in other players' worlds. Some may be optional for completion.
* The original XD patch stayed byte-identical. Removing the prior patch from a preview copy caused a safe rejection on all three seeds.
* After deleting both desktop workspaces, four clean clients used the existing ACS sync protocol to fetch their files. XD and Simpsons each received the correct patch. The other slots received no patches.
* The 54 existing Python engine and VPS tests passed, including simulated rollback after startup failure. Those tests cover the existing controller. They do not exercise a disconnected remote desktop transaction.

**Limits of the evidence.** One Linux machine simulated separate PCs with separate settings and folders. The session handoff used local copies. Player file sync and Archipelago connections used loopback. The test sent protocol messages without running the actual games or emulators. The stop interval includes final calculation and local restart up to a new `RoomInfo` response. Internet transfers, slower PCs, cross-platform parity, large rooms and desktop crash recovery remain open.

**Cost.** The fresh four-player sessions occupied about 153 KiB each, excluding dependencies and backups. The existing private snapshot had about 4.3 MiB of approved runtime inputs, mostly APWorlds and game data. That excludes the AP installation itself. GNU time measured peak resident memory for an individual desktop job process. Total memory across all processes can be higher. A separate reading of the current VPS showed about 9 MiB for the ACS service and 177 MiB for MultiServer. It was a single reading, so it cannot establish the minimum VPS size or a price reduction.

**Existing save exception.** A dry run on a separate copy of the older three-player save stopped before generation. Recorded checks did not agree with delivered items for two slots. Preserve that session as-is. The three successful trials validate fresh games with those YAMLs. They do not establish a safe migration for that save.

### Repeat the original rehearsal

Use a trusted, private snapshot in the format produced by [the backup tool](pull_backup.py). The probe reads the three top-level YAMLs under `game/Players/` and the matching APWorlds, manifest and SM64 hack data under `acs/ap/`. It generates new games in a temporary directory. It does not load the existing save or contact the VPS. Only run this with worlds you trust, since the desktop generator executes them.

Use the Linux AP 0.6.8 binary installation, GNU time, Python 3.10 or newer, PyYAML and `websockets` 16. From the project root, set `ACS_TEST_AP_ROOT` to the installation directory and `ACS_SNAPSHOT` to the snapshot directory. The command below assumes a built release executable.

```sh
for seed in 1234 2026 424242
do
    PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=engine python3 tests/validate_desktop_swap.py \
        --acs target/release/acs --ap "$ACS_TEST_AP_ROOT" \
        --snapshot "$ACS_SNAPSHOT" --seed "$seed" --negative || exit 1
done
```

The temporary server binds to loopback. The probe expects at least nine starting locations per original slot, one existing XD patch and a Simpsons APWorld for the new slot. Keep a fixed snapshot for comparisons. A future latest backup may have a different roster.
