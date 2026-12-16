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
2. **Pick your Archipelago folder** *(only if asked)*
   * Open **Setup** (opens automatically if not found), click **Browse**, pick your Archipelago folder, and click **Save**.
3. **Paste the room code**
   * Paste the code your host sent you into **Room code**.
4. **Send your `.yaml` file**
   * Drag & drop your `.yaml` file onto the window, or click **Send .yaml...**.
5. **Sync and play**
   * Click **Sync**.
   * Once synced, click **Copy** next to the Server address (`localhost:38281`) and click **Launch Archipelago**, then connect your game client to that address.
   * *(Leave this window open while playing so the tunnel stays open and your files auto-update after a Cog-Swap.)*
6. **When you're done**
   * Click **Restore** to put your original files back.

---

## Hosting a Game

1. **Open the app**
   * Double-click `acs` inside the folder you unzipped, then click **Host** at the top.
   * If asked, pick your Archipelago folder under **Setup** (hosting needs an Archipelago folder with Python installed).
2. **Start your room**
   * Type a **Room name**, keep **Tunnel** checked (no port forwarding needed), and click **Start hosting**.
   * Click **Copy room code** and send it to your friends.
3. **Add players**
   * Drag & drop `.yaml` files onto the window (or click **Add .yaml...**).
   * Friends can also send their `.yaml` from their window — they show up in **Players** automatically.
4. **Start playing**
   * Click **Generate world**. Your server starts automatically and friends can connect right away.
5. **Someone joins, leaves, or wants to switch games mid-run?**
   * **Joining / Switching games:** Have them send their new `.yaml` from their window (shows `[joining]` or `[swap from ...]` next to their name).
   * **Leaving:** Click **Remove** next to their name (click **Undo** to cancel).
   * Click **Cog-Swap**. Everyone keeps their progress, all remaining checks rebalance automatically, the server restarts in a couple seconds, and friends just reconnect.
