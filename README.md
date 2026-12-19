# Archipelago Cog Swap

Syncs Archipelago `.apworld`s and patch files from the host to friends, tunnels the server so nobody has to port-forward, and lets players join, leave, or switch games mid-run (`/cog-swap`) without losing progress.

## Download

From the [**Latest Release**](https://github.com/blockheads/archipelago-cog-swap/releases/latest):

* **Joining:** `acs-windows-x86_64.exe` (Windows) or `acs-linux-x86_64` (Linux)
* **Hosting:** `acs-host-windows-x86_64.zip` (Windows) or `acs-host-linux-x86_64.tar.gz` (Linux)

## Joining a game

1. Open `acs` (on Linux, mark it executable first).
2. Make sure **Archipelago folder** points to your Archipelago / MultiworldGG install.
3. Paste the **Room code** from the host.
4. Drag & drop your `.yaml` onto the window. It sends your `.yaml` to the host and auto-syncs all `.apworld`s and your patch file once the world is generated.
   If your game is a custom world, your `.apworld` is sent to the host automatically along with your `.yaml`. Some worlds need an extra data file too (e.g. SM64 Romhack's `.json` in `sm64hack_jsons/custom_jsons/`): drop it onto the window from inside your Archipelago folder and the host gets it in the same place. The host's existing files are never replaced, and programs (`.py`, `.exe`, …) are never sent.
5. Click **Copy** (`localhost:38281`) and **Launch Archipelago**, then connect your game client to `localhost:38281`. Keep `acs` open while playing.
6. Click **Restore** when you're done to put your original files back.

## Hosting a game

1. Unzip the host download, open `acs`, and switch to **Host**.
2. Point **Archipelago folder** at your Archipelago / MultiworldGG install.
3. Click **Start hosting**, click **Copy room code**, and send it to your friends.
4. Drop your own `.yaml` onto the window if you're playing. Friends' `.yaml`s show up in **Players** automatically when they drop theirs.
5. Click **Generate world**. Your server starts locally and friends auto-sync.
6. **Mid-run join / leave / game swap:** Have new or swapping players drop their `.yaml`, click **Remove** on anyone leaving, and click **Cog-Swap**. Everyone keeps their progress and reconnects to `localhost:38281`.

## Examples

### Minecraft (Host) + Yu-Gi-Oh! Forbidden Memories (Friend)

1. **Host (Minecraft):** Opens `acs` → **Host** → **Start hosting** → sends room code to friend → drops `Minecraft.yaml` onto the window.
2. **Friend (Forbidden Memories):** Opens `acs` → pastes room code → drops `Yu-Gi-Oh.Forbidden.Memories.yaml` onto the window. Their name appears on the host's screen and `fm.apworld` syncs automatically if it's in the host's `custom_worlds/`.
3. **Host clicks Generate world:**
   * Host gets `AP_..._P1_Host.apmc` in their session patches and clicks **Launch Archipelago** (opens the `.apmc` directly in Minecraft Client) → connects to `localhost:38281`.
   * Friend clicks **Launch Archipelago** → opens **BizHawk Client**, loads their Forbidden Memories ISO in BizHawk, and connects to `localhost:38281`.
4. **Someone joins later:** New friend pastes the same room code and drops their `.yaml`. Host clicks **Cog-Swap**. Remaining checks rebalance across all players, everyone's existing checks/items stay intact, and everyone reconnects to `localhost:38281`.
