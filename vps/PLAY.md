# Joining a tunneled ACS Dedicated room

Get the matching ACS Desktop build, the room code and the separate game password from your group. Anyone with the room code can manage the game and read all its files. Keep it private.

1. Install Archipelago 0.6.8 and the client or mod for your game. Run `acs-windows-x86_64.exe` on Windows or make `acs-linux-x86_64` executable and run it on Linux.
2. In **Play**, choose your Archipelago installation. Select a saved **Server** or click **New server**, enter an optional name and paste the **Room code**. Click **Connect**. The **ACS Dedicated** section should appear. If your name is already in **Playing as**, skip to step 5.
3. Drop your player YAML into ACS or click **Send files**. Use one player per file with a unique name and a single game. Include required custom worlds and game data. Wait for the upload, then click **Refresh** to check **Next roster**.
4. **Game 0** means the group is still setting up. One person with the generator, Python 3.10 or newer and PyYAML clicks **Generate** when everyone is listed. For a running game, that person uses **Preview changes**, checks the roster, types `SWAP` and clicks **Apply swap**. Players will briefly disconnect during a swap.
5. Click **Refresh**. If prompted, verify the source and digest of each required APWorld before typing `TRUST` and clicking **Trust on this PC**. APWorlds run code on your computer. Select your name and click **Play**.
6. Check the **Sync log** for the full paths of files ACS installed, updated or left unchanged. Use **Game files** to find your patch or mod. Follow your game's setup instructions. In ACS click **Copy address**, then paste that address into your Archipelago game client or tracker. Enter the game password when prompted. Each player copies the address on their own PC.

**Keep ACS open while playing.** If the game disconnects for a swap, wait for ACS to finish syncing, then reconnect. For your next session, reopen ACS, click **Connect** and use the same name. **Disconnect** lets you switch servers and keeps synced files in place. The dedicated room keeps running.

## If something looks wrong

* **Generate is disabled.** Check that a player appears in the next roster and all required custom worlds have been reviewed.
* **Your name is pending.** Ask the group to finish generation or apply the swap. Reconnecting alone cannot activate a pending player.
* **The game cannot connect.** Click **Play** in ACS and copy the address again. The usual address is `127.0.0.1:38281`. Another local port may be chosen if that one is busy.
* **You need your original local files back.** Use **Restore** beside **Send files**. The separate **Restore game** control in recovery changes the game for everyone.
