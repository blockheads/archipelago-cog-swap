# ACS Dedicated pilot

Run this as a new Linux room with its own data directory, key and room code. Prefer a dedicated account. The tunneled service also supports a restricted existing Linux login with filesystem isolation. Leave the existing managed service and its access files in place. Start with player YAMLs for a fresh game. The old save with unmatched deliveries has no verified migration.

## On each desktop

Use **Play** in the matching ACS build. Paste the full Dedicated code and select the Archipelago folder. Anyone with the code can see all YAMLs, patches, dependencies, the world and save. They can also change the roster, start a new game and restore backups. Share the code only with people you trust. Keep the separate MultiServer game password private.

**Tunneled rooms.** In a new room, **Game 0** and a disabled **Generate** button mean the room is waiting for player files. After generation, select your name and press **Play**. Each PC opens its own local connection. Use **Copy address** on that PC, paste the result into the game client or tracker and enter the separate game password. The usual address is `127.0.0.1:38281`. ACS chooses another free port when necessary. Keep ACS running while connected. You can close it when you finish playing and the VPS will keep the room available.

* **Play an active game.** Verify new APWorlds by source and BLAKE3 digest. Type `TRUST` and select **Trust on this PC** for each. This permits those exact bytes on this PC in this room. Select a player and click **Play**. ACS installs shared worlds, supported game data and that slot's player files. **Game files** opens the patch folder. Use **Copy address** to connect. **Restore** in the Play toolbar reverses local installation. Ordinary play needs no ACS Python setup.
* **Submit changes.** Drop a player YAML or use **Send files**. Use one named player per file with a plain top-level game name. Keep filenames stable to replace an active YAML. Include any required APWorld and game-specific data, including manually selected data when automatic matching is ambiguous. Use **Refresh** to review others' submissions. **Remove** stages a departure. **Undo** discards a proposed edit or dependency. Two incompatible submissions for the same slot need review.
* **Generate or swap.** Use a matching AP install with a versioned `manifest.json`, its generator, Python 3.10+ and PyYAML. The built-in ACS engine runs locally. Review pending files first. APWorlds execute code with your local permissions. Pending dependencies become active on the next successful game commit. Click **Generate** in a draft. Mid-game, click **Preview changes**, review joins, departures, changed games and warnings, then type `SWAP` and click **Apply swap**. The desktop rechecks compatibility before shutdown, then recomputes against final progress. Keep ACS open until confirmation. Other desktops can be offline. Reconnect to the same game address after a swap.
* **Replace or recover.** **New game, backups and recovery** offers a manual backup and lists recent backups. Type `NEW` to replace an existing game or `RESTORE` to reinstate a backup with a new game version. Type `RESET` to discard **all** pending edits, including proposals in a restored backup. If the current ZIP fails verification, **Recover archive** selects the last committed ZIP. Review any pending changes in that copy. An interrupted acknowledgement calls for **Check last job** before retrying. A pending job has a deadline. Wait for recovery or a receipt.

The desktop cache lives in `rooms/<endpoint-id>/` under the ACS configuration directory. The verified ZIP contains private player information. The `recovery/` directory holds raw AP output for manual recovery, including spoilers and unusual files that ACS cannot route. Keep these private. Only approved dependencies are used in the temporary generator installation. Supply local base games and ROMs separately. The portable settings currently disable SM64 world updates. No local host configuration travels with the room.

### CLI

Use `acs --json room status --code "$CODE"` for the current revision, active slots, proposed roster, pending paths, APWorld digests and backups. After joining, the saved code can be used by omitting `--code`. Refresh after every room edit. Use the reviewed revision for each command.

```sh
acs push-yaml Alice.yaml "$CODE"
acs push-file world.apworld "$CODE"
acs push-file course.json "$CODE" --path sm64hack_jsons/custom_jsons/course.json
acs room approve "$DIGEST" --code "$CODE" --revision "$REV" --confirm TRUST
acs room generate --code "$CODE" --revision "$REV"
acs join "$CODE" --slot Alice --watch
acs room remove Alice.yaml --revision "$REV"
acs room undo pending/remove/Alice.yaml --revision "$REV"
acs room preview --revision "$REV"
acs room swap --revision "$REV" --confirm SWAP
acs room lookup
acs room backup --revision "$REV"
acs room restore "$BACKUP" --revision "$REV" --confirm RESTORE
```

## Isolated Linux service

Build from the checkout or extract the Dedicated distribution to `~/acs-dedicated`. The headless transport builds independently of the GUI and generator. The controller uses Python 3.10+, websockets 16 and Linux `setpriv` with `--pdeathsig`. Put a separate matching ArchipelagoServer installation in `~/ap-server`. Configure its game password in that installation's `host.yaml`. Keep uploaded APWorlds out of this server installation. MultiServer only needs the server runtime and its local settings.

```sh
cargo build --locked --release -p acs-dedicated
mkdir -p ~/acs-dedicated
cp target/release/acs-dedicated vps/{room.py,dedicated.py,acs-dedicated.service,acs-dedicated-tunnel.service,run-tunneled,pull_backup.py,DEDICATED.md} ~/acs-dedicated/
cp -r vps/draft ~/acs-dedicated/
cd ~/acs-dedicated
python3 -m venv venv
venv/bin/python -m pip install websockets==16.0
venv/bin/python dedicated.py --transport ./acs-dedicated --room "$HOME/acs-pilot" \
  --server "$HOME/ap-server/ArchipelagoServer" \
  --tunnel
```

The controller creates a private directory on first use. If created manually it must be empty and mode 0700. Run one controller per room. The `code` file contains the full room code. Never publish it in logs or packages. To rotate a leaked code, stop the pilot service, replace the private `token` file with `d1-` followed by a freshly generated 32-byte random secret encoded in lowercase hex, then restart and privately distribute the new code. Keep the original `key` for the room identity.

### Choose one service

**Tunneled mode** uses iroh for both room management and gameplay. No public game TCP port is needed. Stop the foreground instance first. The supplied unit runs `run-tunneled` under Landlock, which requires a recent Linux kernel and `setpriv` with Landlock support. Provide the server binary, `host.yaml`, matching `manifest.json` and the `lib`, `data` and `share` directories in `~/ap-server`. The latter three may be symlinks into a trusted, read-only Archipelago installation. Keep the controller, server and room directories private. The service needs a systemd user manager with lingering for unattended operation.

```sh
mkdir -p ~/.config/systemd/user
install -m 600 ~/acs-dedicated/acs-dedicated-tunnel.service ~/.config/systemd/user/acs-dedicated.service
systemctl --user daemon-reload
systemctl --user enable --now acs-dedicated.service
systemctl --user status acs-dedicated.service
```

**Direct mode** works with clients that connect over a public TCP port. Supply `--listen 0.0.0.0:38282 --address your-pilot-host:38282` in place of `--tunnel`. For systemd use the supplied `acs-dedicated.service` and set `ACS_ADDRESS=your-pilot-host:38282` in `~/acs-dedicated/dedicated.env`. Use a separate account and check the firewall, game password and isolation before allowing the port. This unit listens on all IPv4 interfaces.

The room protocol uses iroh discovery and relays by default. `--bind 127.0.0.1:PORT` restricts the transport to direct connections for the automated rehearsal. In tunneled mode a separate protocol and private socket handle game streams. Each game connection must present the room token. In both modes the controller admits players to MultiServer only after the candidate passes startup checks.

## Storage and recovery

* `state.json` selects `versions/<live>/current.archipelago`, `versions/<live>/current.apsave` and `versions/<archive>/session.zip`. Until the first submission the static Desktop draft is used. A pending-only write atomically changes the archive pointer and revision, retaining the previous archive. The active content digest and game version stay fixed. Normal saves advance neither counter.
* The transfer protocol checks SHA-256 and length while streaming. ZIPs are limited to 1 GiB, world and save to 512 MiB each. Desktop limits expanded archives to 2 GiB and 10,000 entries including the manifest. Only Desktop interprets the ZIP. It verifies the active digest and per-entry BLAKE3 hashes before installation or generation.
* A fresh game is computed and staged while players remain connected. A conflicting roster edit invalidates staging. The controller records the transaction before shutdown, flushes the save and makes a complete backup. For swaps, the final-save digest binds the upload to the stopped game. A candidate must return the expected seed in `RoomInfo` before publication. The pointer and job receipt are written together before admitting players.
* The controller expires abandoned jobs independently after 600 seconds by default. Set `--ttl` between 1 and 3600 seconds to adjust. Restarting the service uses the durable pointer and journal. Keep `.acs-transaction.json`, the pointer and referenced directories intact. If a game fails to reopen, inspect service logs and available disk space before restarting. Avoid manually editing an active trio.
* `backups/` holds immutable-by-protocol trios with integrity metadata. A code holder cannot delete them. Monitor space, especially for large mod packs. Keep an independent private copy. For SSH export, use a separate ACS configuration directory with `vps.json` containing `{"dedicated":true,"remote_dir":"/home/pilot/acs-pilot","ssh":["ssh","pilot@host"]}`. Use the helper’s CLI below. It fetches exactly the three selected files into `dedicated-backups/latest/game/` and writes `SHA256SUMS` alongside. It rechecks both remote inventory and local hashes. Retry if an autosave intervened. Preserve server credentials separately.
* Before redirecting players, perform a restore drill and verify checks and item order on reconnect. Never operate two writable services with the same room identity.

```sh
python3 pull_backup.py --config /path/to/private-pilot-config
cd /path/to/private-pilot-config/dedicated-backups/latest
sha256sum -c SHA256SUMS
```
