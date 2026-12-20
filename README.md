# Archipelago Cog Swap

Syncs Archipelago `.apworld`s and patch files from the host to friends, tunnels the server so nobody has to port-forward, and lets players join, leave, or switch games mid-run (`/cog-swap`) without losing progress.

## ACS Desktop and Dedicated pilot

Use the same Windows or Linux Desktop for play and local generation. In **Play**, select a server or paste a Dedicated room code, then click **Connect**. Review new APWorld digests, select your slot and click **Play**. Anyone with the code and compatible generation tools can preview a roster change and apply it. Dedicated runs MultiServer and handles transfers, backups and recovery. Keep this pilot on a separate room code. In tunneled rooms each PC uses **Copy address** after pressing **Play** and keeps ACS open while playing.

[Player walkthrough](vps/PLAY.md) · [Setup, controls and recovery](vps/DEDICATED.md) · [Design and validation](vps/desktop-swap-plan.md)

## Existing managed VPS rooms

Use **Play** on every PC, including the owner's. The VPS keeps the room available when the owner closes ACS. **Room administration** adds remote previews, swaps, backup controls, administrator invitations and a configurable generator RAM target. Use a matching managed-room client. See the [VPS setup and operating guide](vps/README.md).

## Download

From the [**Latest Release**](https://github.com/blockheads/archipelago-cog-swap/releases/latest):

* **Joining:** `acs-windows-x86_64.exe` (Windows) or `acs-linux-x86_64` (Linux)
* **Hosting:** `acs-host-windows-x86_64.zip` (Windows) or `acs-host-linux-x86_64.tar.gz` (Linux)

## Updating ACS

If you're on v0.2.10 or earlier, download the latest release once and start the new executable. Keep it in a folder you can write to. Both downloads include the matching host engine. Hosting still requires Python 3.10 or newer and PyYAML.

ACS checks GitHub for stable releases in the background when the window opens. Click **Update & restart** when you're done playing or hosting. ACS checks the file size, SHA-256 digest and version before replacing the executable. Your session and settings stay in place. Use **Updates** to check manually or turn off startup checks.

For the command line, `acs update --check` reports availability and `acs update` installs the update for the next launch. Other commands skip the update check. If you set an engine folder in **Host → Advanced**, `--engine-dir` or `ACS_ENGINE_DIR`, you maintain that separate copy yourself. Clear the override to use the built-in engine.

## Joining a game

1. Open `acs` (on Linux, mark it executable first).
2. Make sure **Archipelago folder** points to your Archipelago / MultiworldGG install.
3. Under **Play → Server**, choose a saved room or click **New server** and paste the host's **Room code**. Give it an optional name. Click **Connect**. ACS remembers the server and player for your next session and waits for you to connect.
4. Drop your player YAML to send it to the host and select your slot. If your slot already exists, you can click your name in the roster instead.
5. Check the **Sync log** for each file's full path and whether ACS installed, updated or reused it. **Open Archipelago folder** opens the destination folder. Click **Copy** next to the server address for your game client. Use **Launch with patch** or follow your slot’s setup instructions.
6. Keep ACS open for automatic updates and tunneled gameplay. **Disconnect** stops syncing and lets you choose another server. **Restore** puts your original local files back. **Forget** removes the selected server from your saved list.

## Hosting a game

1. Unzip the host download, open `acs`, and switch to **Host**.
2. Point **Archipelago folder** at your Archipelago / MultiworldGG install.
3. Click **Start hosting**, click **Copy room code**, and send it to your friends.
4. Drop your own `.yaml` onto the window if you're playing. Friends' `.yaml`s show up in **Players** automatically when they drop theirs.
5. Review any pending dependencies, then click **Generate world**. Your server starts locally and friends auto-sync. The roster refreshes check counts after MultiServer saves progress. Progress updates leave game files and connections alone.
6. For a mid-run change, have new or swapping players drop their `.yaml` and click **Remove** on anyone leaving. **Dry-run** previews the swap against the last saved progress. **Cog-Swap** runs the checks again before applying it. After a successful swap, reconnect to `127.0.0.1:38281`.

## Player files and setup

Drop one player YAML or choose **Send files**. By default ACS looks for a single matching game in your local `custom_worlds`. It skips sending a world already published by the host with the same contents. For SM64 Romhack, a simple `json_file` setting also sends the matching custom JSON from `sm64hack_jsons/custom_jsons/`, preserving its subfolders. Clear **Auto-send matching .apworld and game data with my YAML** to send just your YAML.

For weighted settings, ambiguous matches or other dependencies, select the world or data files explicitly. Choose JSON, TXT, CSV or XML files from a game-specific folder inside Archipelago. The host gets them at the same relative path. Base games, ROMs, player saves and server data stay local.

The host sees YAMLs in **Players** immediately. New dependencies wait in the session’s `.acs-inbox/` under **Files awaiting review**. Use **Inspect files**, then **Install** or **Reject**. Installed worlds sync to the room automatically. Extra game data stays on the host. Uploads cannot overwrite a different installed dependency.

**Trusted rooms only.** Before starting the host, you can enable **Automatically install uploads from trusted friends** or run `acs host my_session --trust-uploads` to skip review. Anyone with the room code can then install an APWorld. Archipelago runs the Python code inside these files on the host and on players’ machines. Leave this setting off unless everyone with the code is trusted.

The room shares custom worlds and optional YAML templates before you choose a slot. Selecting a player syncs their generated patches, mod archives and companion files to `acs_patches/` with nested folders intact. ACS uses AP’s slot numbers and container metadata. Unknown files, spoilers, server saves and base games stay out of the pack. Slot selection controls downloads. Anyone with the room code can choose a player, so only share it with trusted friends.

On the host, use **Play as** to choose your own slot. **Launch with patch** uses a local working copy under the session’s `play/` so client-generated files stay separate from the shared patches. Both screens show game instructions and a **Setup guide** link.

* For [Factorio](https://archipelago.gg/tutorial/Factorio/setup_en), click **Install mod** and choose the game’s `mods` directory. ACS copies the seed ZIP intact.
* For [Civilization VI](https://archipelago.gg/tutorial/Civilization%20VI/setup_en), install the base mod first. Click **Back up and install** and select `civilization_archipelago_mod`. ACS saves any replaced files in an adjacent backup folder and installs the five seed files.
* For [Kingdom Hearts](https://github.com/ArchipelagoMW/Archipelago/blob/main/worlds/kh1/docs/kh1_en.md), give the ZIP and your extracted game data to `mod_generator.exe`, then install the generated mod through OpenKH. For [Kingdom Hearts 2](https://archipelago.gg/tutorial/Kingdom%20Hearts%202/setup_en), import the seed ZIP directly through OpenKH.

Supply your own ROMs, game installs and saves locally. **Restore** reverses the synced files inside Archipelago. It leaves separately installed game mods and host-approved dependencies in place.

### Command line

```sh
acs push-yaml Alice.yaml ROOM_CODE
acs push-file my_game.apworld ROOM_CODE
acs push-file course.json ROOM_CODE --path sm64hack_jsons/custom_jsons/course.json
acs join ROOM_CODE --slot "Blue Fox" --watch
```

Use `push-yaml --yaml-only` to skip dependencies or `push-yaml --with-world` to require a matching custom world. The host can list pending files with `/inbox` and use `/accept <file>` or `/reject <file>` with the displayed relative path. File limits are 512 KiB per YAML, 128 MiB per custom world and 16 MiB per data file.

## How swaps protect progression

Archipelago applies each game's rules, locks fixed rewards, fills open checks and tests whether the players can finish. The server file records the resulting placements and the order in which checks can become reachable. It omits the rules and lock markers. Shuffling that file again can put a key behind its own door or move a fixed reward like **Egypt saved** away from the last Forbidden Memories duel.

Cog-Swap runs the host's generator with the original seed. A temporary helper world reserves completed checks before Archipelago fills the remaining ones. It accounts for items already received from players who left and checks every goal against saved progress. The helper stays out of the published session. If an old check sent an item to a player who left, its new recipient gets the replacement on reconnect.

Some patches, including Pokémon XD, record which checks give local items. If too few other checks remain after a departure, try staging the replacement game in the same swap. A rejected swap leaves the existing world and save in place.

Keep the original `session_meta.json`, world, save, patches and game versions together. A swap stops if a continuing player's check IDs, world settings, connection identity or patch would be incompatible. This can happen when a game embeds a slot number in its patch. Race seeds and item-link groups are unsupported. Swaps cannot repair a world damaged by a previous reshuffle. Successful swaps keep the previous session files under `backups/`.

## Hosting an existing game

Select an empty session, click **Start hosting** and choose **Import game**. Pick the original `AP_*.zip` to bring in the world and player files together. A standalone `.archipelago` contains only the world. ACS copies the adjacent matching `.apsave` when present. Keep the originals. ACS looks for the matching player names and games in your session's `Players/`, beside the game file, in a neighboring `Players/` or `players/` directory and in Archipelago’s configured player folder.

The command line supports `acs import AP_123.zip my_session --save path/to/game.apsave`. The original numeric generation seed is required for swaps. ACS reads it from the first line of the ZIP’s spoiler file and keeps the spoiler out of the pack. If that header is missing, you can still host the game. To enable swaps supply the original generator input with `--seed` at import. The room’s public seed name is a different number.

## Examples

### Minecraft (Host) + Yu-Gi-Oh! Forbidden Memories (Friend)

1. **Host (Minecraft):** Opens `acs` → **Host** → **Start hosting** → sends room code to friend → drops `Minecraft.yaml` onto the window.
2. **Friend (Forbidden Memories):** Opens `acs` → pastes room code → drops `Yu-Gi-Oh.Forbidden.Memories.yaml` onto the window. Their name appears on the host's screen. If the friend supplies `fm.apworld`, the host approves it once and it syncs to everyone.
3. **Host clicks Generate world:**
   * Host gets `AP_..._P1_Host.apmc` in their session patches and selects their slot under **Play as**, then clicks **Launch with patch** → connects to `127.0.0.1:38281`.
   * Friend clicks **Open Archipelago Launcher** → opens **BizHawk Client**, loads their Forbidden Memories ISO in BizHawk, and connects to `127.0.0.1:38281`.
4. **Someone joins later:** New friend pastes the same room code and drops their `.yaml`. Host clicks **Cog-Swap**. Remaining checks rebalance across all players, everyone's existing checks/items stay intact, and everyone reconnects to `127.0.0.1:38281`.
