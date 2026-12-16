# Archipelago Cog Swap (`acs`)

A dead-simple wrapper around any **Archipelago** or **MultiworldGG** installation:

1. **Zero-Friction Sync & Zero Port Forwarding:** One person clicks **Start Hosting** and shares a single Room Code. Friends paste that code to auto-sync the host's `.apworld` files & patches, drop their `.yaml` right onto the window, and connect to `localhost:38281` over an automatic `iroh` P2P tunnel (no router port-forwarding needed).
2. **`/cog-swap` Mid-Seed Rebalancing:** Add players, remove players, or swap games **mid-run** while everyone else keeps 100% of their progress (`checked_locations`, `slot_data`, `seed_name`, and `received_items`).

---

## Download

Grab the latest release from [**GitHub Releases (v0.2.0)**](https://github.com/blockheads/archipelago-cog-swap/releases/latest):

* **Playing with a host (no Python needed):**
  * **Windows:** `acs-windows-x86_64.exe`
  * **Linux:** `acs-linux-x86_64`
* **Hosting a session (includes the `engine/` `/cog-swap` rebalancer):**
  * **Windows:** `acs-host-windows-x86_64.zip` (unzip anywhere)
  * **Linux:** `acs-host-linux-x86_64.tar.gz` (extract anywhere)

---

## How to Use the GUI

### For Players (Friends Joining a Host)
1. **Open `acs`:**
   * **Windows:** Double-click `acs-windows-x86_64.exe`.
   * **Linux:** Make it executable once (`chmod +x acs-linux-x86_64`), then double-click it or run `./acs-linux-x86_64`.
2. **First run only (if not auto-detected):** If **Setup (Required!)** is open at the top, click **Browse...** and pick your Archipelago / MultiworldGG folder, then click **Save Setup**.
3. **Send your `.yaml` (if joining or switching games):**
   * Paste the **Room Code** your host gave you.
   * **Drag & drop your `.yaml` file anywhere onto the window** (or click **Pick .yaml File...**). It uploads to the host automatically.
4. **Sync & Play:**
   * Click the big green **Sync & Play** button.
   * `acs` downloads the host's `.apworld`s + your slot patch, enables background **Auto-Sync** (for future Cog-Swaps), and opens a local tunnel (`TUNNELED ✓`).
   * Click **Copy Address** (usually `localhost:38281`) and **Launch Archipelago**, then connect your game client to that address! *(Click **Open Patches** if your game uses a ROM patch file.)*
5. **When you're done playing:** Click **Restore My Archipelago** to put your original `custom_worlds/` folder back exactly as it was.

---

### For the Host
> **Host requirement:** Point Setup at a Python-capable Archipelago/MultiworldGG installation (so `/cog-swap` can load `.apworld` logic) and run `acs` from the unzipped `acs-host-*` bundle (with `engine/` next to the binary).

1. **Open `acs`** (double-click `acs.exe` / `./acs`) and click the **Host** button at the top.
2. **Start Hosting:**
   * Give your room a name (keep **Auto-tunnel (no port forwarding)** checked so nobody has to touch router settings).
   * Click **Start Hosting**, then click **Copy Code for Friends** and paste it in Discord.
3. **Collect Players:**
   * **Drag & drop `.yaml` files onto the window** (or click **+ Add .yaml...**), and/or let friends drag their `.yaml` files onto their own `acs` window — they appear in your **Players** list automatically.
4. **Start the Multiworld:**
   * Click **Generate World & Play**. `acs` generates the seed, starts Archipelago `MultiServer`, and publishes the room to friends.
5. **Add, Remove, or Swap Players Mid-Game (`Cog-Swap`):**
   * **Someone joins or switches games:** They drop their new `.yaml` onto their window (shows a green **`JOINING`** or amber **`SWAPPING`** badge in your list).
   * **Someone leaves:** Click **Remove** next to their name (shows a red **`LEAVING`** badge, with a 1-click **Undo**).
   * Click **Cog-Swap** (or **Preview (Dry-Run)** first). `acs` automatically saves `MultiServer`, rebalances all remaining checks across active players while preserving everyone's progress, restarts `MultiServer`, and auto-syncs friends to the new epoch!

---

<details>
<summary><strong>CLI Reference & Building from Source</strong></summary>

### CLI Commands
```bash
# Configure paths
acs setup --ap-root /path/to/Archipelago

# Host (with automatic iroh tunnel + MultiServer supervision)
acs generate acs_session
acs host acs_session --name "Friday Multiworld"

# Player
acs push-yaml my_game.yaml <ROOM_CODE>
acs join <ROOM_CODE> --slot Alice --watch
acs disable
```

### Build & Test from Source
```bash
cargo build --release
cargo test
PYTHONPATH=engine pytest engine/tests/ -v
```

</details>

GPL-3.0-or-later.
