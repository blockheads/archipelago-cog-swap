# Archipelago Cog Swap (`acs`)

A hybrid Rust + host-only Python wrapper around any generic **Archipelago** (or **MultiworldGG**) installation:

1. **Zero-friction Host-to-Client Sync (`iroh` P2P):** One person hosts and shares a room code. Friends automatically sync the host's exact `custom_worlds/*.apworld` files, per-slot patch files, and room connection info—reversibly, without overwriting their own Archipelago setup. Friends can also push `.yaml` files directly to the host (auto-accepted into `Players/`).
2. **`/cog-swap` Mid-Seed Rebalancing:** Add players, remove departing players, or let players swap games **mid-multiworld** without losing anyone's progress. Continuing players keep their `checked_locations`, `slot_data`, `seed_name`, and prefix-identical `received_items`; all remaining unreceived items (including items formerly sitting inside a departed player's world) are logically rebalanced across the active players' remaining unchecked locations.

---

## Architecture

* **Single Native Binary (`acs` — Rust CLI + `eframe`/`egui` GUI):**
  * **Clients need zero Python installed.**
  * P2P transfers over `iroh` (NAT traversal + relay fallback, BLAKE3 verified, zstd compressed).
  * Crash-safe journaled `join`/`enable`, live in-place updates on `/cog-swap` epoch bumps, and `disable` to restore original Archipelago files.
  * Supervises your existing Archipelago `MultiServer` unmodified (or runs `--no-server` for sync-only).
* **Host-Only Python Engine (`engine/acs_engine`):**
  * Runs inside the host's Archipelago Python environment so `.apworld` logic rules, `MultiWorld`, `Fill.distribute_items_restrictive`, `.archipelago`, and `.apsave` are handled natively.

---

## Quickstart

### Build
```bash
cargo build --release   # target/release/acs
```

### 1. Setup (Host & Players)
```bash
acs setup --ap-root /path/to/Archipelago
```
Or launch the desktop window with `acs gui` (or double-click the binary).

### 2. Host a Session
Place initial `.yaml` files in `acs_session/Players/` (or let friends push them via `acs push-yaml`):
```bash
acs generate acs_session
acs host acs_session --name "Friday Multiworld" --address your-host.example.com:38281 --port 38281
```
Share the printed **Room Code** (`<endpoint_id>:<token>`) with friends.

Inside the host console, all normal Archipelago `MultiServer` commands (`/players`, `/send`, `/hint`, etc.) work as usual, plus:
* `/roster` — View active players, check counts, and staged `Players/*.yaml` files.
* `/remove <player>` — Move a departing player's YAML to `Players/_removed/`.
* `/cog-swap --dry-run` — Preview a rebalance before applying it.
* `/cog-swap` — Save & pause `MultiServer`, rebalance `.archipelago` + migrate `.apsave`, republish the new epoch over P2P, and restart `MultiServer` on the same port.
* `/sync-refresh` — Republish `custom_worlds/` & patches live.

### 3. Join as a Player (No Python Needed)
```bash
# Push your YAML to the host (auto-accepted into host's Players/)
acs push-yaml my_game.yaml <ROOM_CODE>

# Sync host's .apworlds + your slot patch (add --watch to auto-sync after /cog-swap)
acs join <ROOM_CODE> --slot Alice --watch

# Restore your original Archipelago folder when done
acs disable
```

---

## Verification & Tests

```bash
# Rust unit & integration tests (P2P sync, reversible deploy, Rust<->Python IPC, MultiServer supervisor)
cargo test

# Python /cog-swap engine tests (state round-trip, cardinality balancing, leave/join/swap & Sphere-0 unblocking)
PYTHONPATH=engine pytest engine/tests/ -v
```

GPL-3.0-or-later.
