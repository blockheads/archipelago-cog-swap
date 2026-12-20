# Archipelago Cog Swap

Syncs Archipelago `.apworld`s and patch files from the host to friends, tunnels the server so nobody has to port-forward, and lets players join, leave, or switch games mid-run (`/cog-swap`) without losing progress.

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
3. Paste the **Room code** from the host.
4. Drag & drop your `.yaml` onto the window. It sends your `.yaml` to the host and auto-syncs all `.apworld`s and your patch file once the world is generated.
5. Click **Copy** (`localhost:38281`) and **Launch Archipelago**, then connect your game client to `localhost:38281`. Keep `acs` open while playing.
6. Click **Restore** when you're done to put your original files back.

## Hosting a game

1. Unzip the host download, open `acs`, and switch to **Host**.
2. Point **Archipelago folder** at your Archipelago / MultiworldGG install.
3. Click **Start hosting**, click **Copy room code**, and send it to your friends.
4. Drop your own `.yaml` onto the window if you're playing. Friends' `.yaml`s show up in **Players** automatically when they drop theirs.
5. Click **Generate world**. Your server starts locally and friends auto-sync.
6. For a mid-run change, have new or swapping players drop their `.yaml` and click **Remove** on anyone leaving. **Dry-run** previews the swap against the last saved progress. **Cog-Swap** runs the checks again before applying it. After a successful swap, reconnect to `localhost:38281`.

## How swaps protect progression

Archipelago applies each game's rules, locks fixed rewards, fills open checks and tests whether the players can finish. The server file records the resulting placements and the order in which checks can become reachable. It omits the rules and lock markers. Shuffling that file again can put a key behind its own door or move a fixed reward like **Egypt saved** away from the last Forbidden Memories duel.

Cog-Swap runs the host's generator with the original seed. A temporary helper world reserves completed checks before Archipelago fills the remaining ones. It accounts for items already received from players who left and checks every goal against saved progress. The helper stays out of the published session. If an old check sent an item to a player who left, its new recipient gets the replacement on reconnect.

Some patches, including Pokémon XD, record which checks give local items. If too few other checks remain after a departure, try staging the replacement game in the same swap. A rejected swap leaves the existing world and save in place.

Keep the original `session_meta.json`, world, save, patches and game versions together. A swap stops if a continuing player's check IDs, world settings, connection identity or patch would be incompatible. This can happen when a game embeds a slot number in its patch. Race seeds and item-link groups are unsupported. Swaps cannot repair a world damaged by a previous reshuffle. Successful swaps keep the previous session files under `backups/`.

## Examples

### Minecraft (Host) + Yu-Gi-Oh! Forbidden Memories (Friend)

1. **Host (Minecraft):** Opens `acs` → **Host** → **Start hosting** → sends room code to friend → drops `Minecraft.yaml` onto the window.
2. **Friend (Forbidden Memories):** Opens `acs` → pastes room code → drops `Yu-Gi-Oh.Forbidden.Memories.yaml` onto the window. Their name appears on the host's screen and `fm.apworld` syncs automatically if it's in the host's `custom_worlds/`.
3. **Host clicks Generate world:**
   * Host gets `AP_..._P1_Host.apmc` in their session patches and clicks **Launch Archipelago** (opens the `.apmc` directly in Minecraft Client) → connects to `localhost:38281`.
   * Friend clicks **Launch Archipelago** → opens **BizHawk Client**, loads their Forbidden Memories ISO in BizHawk, and connects to `localhost:38281`.
4. **Someone joins later:** New friend pastes the same room code and drops their `.yaml`. Host clicks **Cog-Swap**. Remaining checks rebalance across all players, everyone's existing checks/items stay intact, and everyone reconnects to `localhost:38281`.
