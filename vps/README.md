# Managed room on Linux

For the separate **ACS Dedicated** pilot, use [the Dedicated guide](DEDICATED.md). The instructions below apply to the existing managed service and its administrator codes.

The desktop app uses **Play** for both players and administrators. Keep the existing game address and game password. Give players the matching ACS build and the player room code. The managed server checks this code on downloads and uploads. An older desktop build can still connect to an ordinary local host, but cannot sync a managed room.

## In the app

In **Play**, choose a saved **Server** or use **New server** to paste your player room code. Click **Connect** to start syncing. The **Sync log** shows the full destination of each file. **Disconnect** stops automatic updates and lets you choose a different room. Enter the game address in the game client.

**Play → Room administration** opens automatically for a saved administrator after connecting. Refresh before reviewing the staged roster. Uploads add YAMLs for the next operation. An identical retry is safe. To replace a different YAML with the same filename, remove its staged entry first. Player codes are shared, so slot names alone do not establish ownership.

* **Player** can submit YAMLs, propose dependencies, select a slot, sync, and play.
* **Administrator** can also remove and undo staged entries, preview and apply swaps. A successful preview unlocks **Apply swap** for the current roster. Type `SWAP` to confirm. Changing the roster requires another preview.
* **Owner** can also approve or reject dependencies, back up, restore, start a new game, change worker memory, and issue or revoke admin codes. Under **Manage administrators**, create a code per friend. Send that code privately with the player code. The recipient pastes the player code into **Room code** and the admin code into **Room administration**. Copy each new admin code before refreshing. Revoke it if lost.

Custom APWorlds contain executable Python that also syncs to players. Verify the source and digest before typing `INSTALL`. Do not enable trusted uploads on a managed room. Keep base games and ROMs on player machines. The offline worker needs local copies of any required generation data, including SM64 hack JSON files.

**Generator RAM target** controls the next preview, swap or generation. **Automatic** uses Linux memory management without an ACS threshold. A numeric setting requests reclaim above that many MiB using systemd `MemoryHigh`. Both `MemoryMax` and `MemorySwapMax` remain unlimited within the host's actual resources. Disk paging requires active swap on the VPS. A lower target can slow jobs. A job can still run out of memory if the system exhausts RAM and swap. The game and sync processes run in separate services.

A preview reads a snapshot while the game runs. Applying a swap stops MultiServer, captures its last save, checks the proposed swap again in a private work folder, and restarts MultiServer. A failed validation or startup restores the previous session. Starting a new game (`NEW`) and restoring a backup (`RESTORE`) replace the game after an automatic backup. Manual backups use the latest on-disk save. Backups include the world, save, metadata, player inputs and patches. Preserve generator versions and installed dependencies separately.

If a legacy save reports unmatched checks, keep playing the current game or restore a known compatible backup after reviewing what progress it contains. Do not grant items based on the number of mismatches.

## Service layout

The supplied unit is for a dedicated Linux user with systemd user units, cgroup v2 and a separate system service named `archipelago.service`. It assumes an existing password-protected game on port 38281. The Linux worker uses Python 3 with PyYAML and a recent `setpriv` supporting Landlock. Adjust the unit and worker paths for other layouts.

* `~/acs/acs` is the Linux binary. `~/acs/room.py` is the trusted controller. `~/acs/room.env` contains `ACS_ADDRESS=your.host:38281`. The address is public to room members. The game service retains the actual password.
* `~/acs/ap/` contains the matching frozen Archipelago generator, host settings, approved custom worlds and data. The example uses the same release of the read-only runtime in `/opt/archipelago/{lib,data,share}`. Keep the worker offline by disabling world auto-updaters. Run `~/acs/acs setup --ap-root "$HOME/acs/ap" --store "$HOME/acs/cache" --python /usr/bin/python3`.
* `~/game/` holds the authoritative world and save, matching `session_meta.json`, `Players/`, `patches/`, and persistent `key` and `token`. Only one host should use a given identity. During migration keep the latest server save. Retire the old PC host.
* `~/game/access.json` holds a random 32-byte owner secret as hex in the `owner` field and an `admins` object. Protect credentials with mode 0600 and private parent directories. The owner client stores `acs-admin:<endpoint-id>:<owner-secret>` in `rooms/<endpoint-id>.key` under the ACS config folder. Never distribute this file with the client. The endpoint ID is the part of the player code before the colon.
* `~/game/memory.json` holds the selected integer in MiB, with 0 for Automatic. `~/game/backups/` stores timestamped snapshots in UTC. Back up these files off the VPS separately and monitor free disk space.
* Grant the dedicated account passwordless permission only to start and stop `archipelago.service` with `/usr/bin/systemctl`. Its stop must save cleanly. Install `acs-room.service` in `~/.config/systemd/user/`, enable lingering for the account, and run `systemctl --user daemon-reload` and `systemctl --user enable --now acs-room.service`.

Check `systemctl --user status acs-room`, `systemctl status archipelago`, and `swapon --show`. While a job runs, inspect `systemctl --user show acs-generator -p MemoryHigh -p MemoryPeak -p MemorySwapPeak`. The controller serializes jobs and retries recovery of incomplete transactions when the room starts. Keep `.acs-transaction.json` and its referenced backup until recovery completes.

For automation, `acs --json manage status` returns the current revision. Pass this revision with `--revision` on each state-changing command, for example `acs manage memory 384 --revision "$revision"`. Refresh after each change. Use `acs manage --help` for supported actions.

## Private copy on the owner's Linux PC

Run `acs-vps backup` on a PC with the existing `~/.config/archipelago-cog-swap/vps.json`, SSH access and rsync. The wrapper and `pull_backup.py` live beside the Linux client. The copy uses SSH independently of the ACS network service. It checks SHA-256 digests on both sides and repeats the inventory after transfer. If a save changes during the copy, retry. The last verified copy stays in place.

`~/.config/archipelago-cog-swap/vps-backups/latest/` points to the newest complete snapshot. This is a manual pull. Each successful pull keeps its own timestamped directory. Keep these copies private. They contain player settings and game information. The game directory includes the world, matching save, metadata, Players and patches. The acs/ap directory contains approved worlds, settings and game data. Credentials, unreviewed uploads, Archipelago binaries, ROMs and players' local in-game saves are excluded. Retain the matching Archipelago release and private access files separately.

To check a snapshot, run `sha256sum -c SHA256SUMS` in its directory. For recovery, work on a fresh copy. Keep `current.apsave` next to `current.archipelago` with the same basename. Start the matching Archipelago server against the copied `current.archipelago` and verify player checks before redirecting players. Stop the original game before anyone resumes playing on a replacement host, or the two saves will diverge. For a managed replacement, restore the game folder and approved dependencies to the matching runtime, and provision room access separately. Do not upload the private backup to a public room.
