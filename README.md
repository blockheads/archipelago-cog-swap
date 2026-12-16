# Archipelago Cog Swap

Play Archipelago with friends without manually passing files around, port forwarding, or restarting your whole run when someone joins, leaves, or switches games.

## Download

Go to the [**Latest Release**](https://github.com/blockheads/archipelago-cog-swap/releases/latest) page:

* **Joining a friend's game?**
  * **Windows:** Download `acs-windows-x86_64.exe`
  * **Linux:** Download `acs-linux-x86_64`
* **Hosting the game?**
  * **Windows:** Download and unzip `acs-host-windows-x86_64.zip`
  * **Linux:** Download and extract `acs-host-linux-x86_64.tar.gz`

---

## Joining a Game (Friends)

1. **Open the app**
   * **Windows:** Double-click `acs-windows-x86_64.exe`.
   * **Linux:** Right-click `acs-linux-x86_64` → Properties → Allow executing as program (or run `chmod +x acs-linux-x86_64` once), then double-click it.
2. **Pick your Archipelago folder** *(if not already auto-detected)*
   * Click **Browse** next to **Archipelago folder**, pick your Archipelago folder, and click **Save**.
3. **Paste the room code**
   * Paste the code your host sent you into **Room code** — syncing starts automatically.
4. **Drop your `.yaml` file**
   * Drag & drop your `.yaml` file anywhere onto the window (or click **Send .yaml...**).
   * Your slot name is filled in automatically, your `.yaml` is sent to the host, and all `.apworld`s + your personal patch file (like `.apmc`) sync automatically as soon as the host generates the world.
5. **Play**
   * Click **Copy** next to the Server address (`localhost:38281`) and click **Launch Archipelago**.
   * If your game uses a patch file (like Minecraft's `.apmc`), **Launch Archipelago** opens it directly in Archipelago for you. Connect your game client to `localhost:38281`.
   * *(Leave this window open while playing so the tunnel stays open and your files auto-update after a Cog-Swap.)*
6. **When you're done**
   * Click **Restore** to put your original Archipelago files back.

---

## Hosting a Game

1. **Open the app**
   * Double-click `acs` inside the folder you unzipped, then click **Host** at the top.
   * Make sure **Archipelago folder** points to your Archipelago folder (with Python installed).
2. **Start your room**
   * Click **Start hosting** (tunneling and port setup are automatic — no port forwarding needed).
   * Click **Copy room code** and send it to your friends.
3. **Wait for players**
   * Friends drop their `.yaml` files on their own windows — they show up in **Players** automatically.
   * If you're playing too, drag & drop your own `.yaml` file onto the Host window.
4. **Generate and play**
   * Click **Generate world**. Your server starts automatically and every friend's `.apworld`s and patch files (like `.apmc`) sync to them automatically.
5. **Someone joins, leaves, or wants to switch games mid-run?**
   * **Joining / Switching games:** Have them drop their new `.yaml` onto their window (shows `joining` or `swap from ...` next to their name).
   * **Leaving:** Click **Remove** next to their name (click **Undo** to cancel).
   * Click **Cog-Swap**. Everyone keeps their progress, all remaining checks rebalance automatically, the server restarts in a couple seconds, and friends just reconnect.

*(Optional room name, custom port, password, Python, and engine paths are under **Advanced** on the Host tab if you ever need them.)*

---

## Example: Playing Minecraft + Hollow Knight with Friends

Suppose **Alex** is hosting and playing **Minecraft**, **Sam** is playing **Hollow Knight**, and **Jordan** wants to join halfway through with **Stardew Valley**:

1. **Alex (Host)** opens `acs`, clicks **Host** → **Start hosting**, clicks **Copy room code**, and pastes it in Discord.
2. **Alex** drags `Alex_Minecraft.yaml` onto the Host window.
3. **Sam** opens `acs`, pastes the room code, and drags `Sam_HollowKnight.yaml` onto the window.
   * Sam's name appears in Alex's **Players** list automatically.
   * Any custom `.apworld` files in Alex's `custom_worlds/` sync to Sam automatically.
4. **Alex** clicks **Generate world**.
   * Archipelago generates the multiworld and creates `AP_..._P1_Alex.apmc` (Minecraft) and the multiworld server file.
   * Alex's local server starts automatically — no router port forwarding needed.
   * If a friend is playing Minecraft instead of Alex, their `AP_..._P2_Friend.apmc` downloads automatically and **Launch Archipelago** opens it right in Archipelago's Minecraft Client.
5. **Sam** clicks **Copy** (`localhost:38281`) and **Launch Archipelago**, launches Hollow Knight, and connects to `localhost:38281`. Both play normally.
6. **Two hours later, Jordan wants to join with Stardew Valley:**
   * **Jordan** opens `acs`, pastes the same room code, and drags `Jordan_Stardew.yaml` onto the window.
   * **Alex** sees `Jordan  Stardew Valley  joining` in **Players** and clicks **Cog-Swap**.
   * Alex and Sam keep all their checked locations and received items, remaining items rebalance across all 3 games, any new `.apworld`s sync automatically, and all 3 connect to `localhost:38281` and keep playing.
