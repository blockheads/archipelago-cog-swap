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
   * If you see **Setup (Required!)**, click **Browse...**, pick your Archipelago folder, and click **Save Setup**.
3. **Paste the Room Code**
   * Paste the code your host sent you into the **Room Code** box.
4. **Send your `.yaml` file**
   * Drag & drop your `.yaml` file straight onto the window (or click **Pick .yaml File...**).
5. **Sync & Play**
   * Click the big green **Sync & Play** button.
   * Once it says **Ready**, click **Copy Address** and **Launch Archipelago**, then paste that address (`localhost:38281`) into your game client and connect!
   * *(Keep this window open while playing — it keeps your connection working and auto-updates your files if the host runs Cog-Swap.)*
6. **When you're done**
   * Click **Restore My Archipelago** to put your own files back how they were.

---

## Hosting a Game

1. **Open the app**
   * Double-click `acs` inside the folder you unzipped, then click **Host** at the top.
   * If asked, pick your Archipelago folder under **Setup** (hosting needs an Archipelago folder with Python installed).
2. **Start your room**
   * Type a **Room Name** and click **Start Hosting** (leave **Auto-tunnel** checked so you don't have to port forward).
   * Click **Copy Code for Friends** and send it to your group.
3. **Add players**
   * Drag & drop `.yaml` files onto the window (or click **+ Add .yaml...**).
   * Friends can also drag their own `.yaml` onto their window — they'll pop into your **Players** list automatically.
4. **Start playing**
   * Click **Generate World & Play**. Your server starts automatically and friends can connect right away.
5. **Someone joins, leaves, or wants to switch games mid-run?**
   * **Joining / Switching games:** Have them drop their new `.yaml` onto their window (you'll see a **`JOINING`** or **`SWAPPING`** tag next to their name).
   * **Leaving:** Click **Remove** next to their name (you can click **Undo** if you change your mind).
   * Click **Cog-Swap**. Everyone keeps their progress, all remaining checks rebalance automatically, the server restarts in a couple seconds, and friends just reconnect!
