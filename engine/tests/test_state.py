from __future__ import annotations

import json
import subprocess
import sys
import zipfile
from pathlib import Path

from acs_engine.ap_loader import FallbackNetworkItem, FallbackNetworkSlot
from acs_engine.state import (
    empty_apsave,
    inspect_session,
    load_apsave,
    load_multidata,
    save_apsave,
    save_multidata,
)


def _sample_multidata() -> dict:
    return {
        "seed_name": "987654321",
        "slot_info": {
            1: FallbackNetworkSlot("Alice", "Hollow Knight"),
            2: FallbackNetworkSlot("Bob", "Stardew Valley"),
        },
        "connect_names": {"Alice": (0, 1), "Bob": (0, 2)},
        "locations": {
            1: {101: (201, 2, 1), 102: (101, 1, 0)},
            2: {201: (102, 1, 1), 202: (202, 2, 0)},
        },
        "slot_data": {1: {"start": "Dirtmouth"}, 2: {"farm": "Standard"}},
        "precollected_items": {1: [], 2: []},
    }


def test_multidata_and_apsave_roundtrip_and_zip(tmp_path: Path) -> None:
    md = _sample_multidata()
    md_path = tmp_path / "current.archipelago"
    save_path = tmp_path / "current.apsave"

    save_multidata(md_path, md)
    version, loaded_md = load_multidata(md_path)
    assert version == 3
    assert loaded_md["seed_name"] == "987654321"
    assert loaded_md["connect_names"] == {"Alice": (0, 1), "Bob": (0, 2)}

    # Also verify loading from a .zip wrapper (like Archipelago output zips)
    zip_path = tmp_path / "AP_987654321.zip"
    with zipfile.ZipFile(zip_path, "w") as zf:
        zf.write(md_path, arcname="AP_987654321.archipelago")
    v2, loaded_from_zip = load_multidata(zip_path)
    assert v2 == 3
    assert loaded_from_zip["seed_name"] == "987654321"

    save = empty_apsave(md)
    save["location_checks"][(0, 1)].add(101)
    save["received_items"].setdefault((0, 2, True), []).append(FallbackNetworkItem(201, 101, 1, 1))
    save_apsave(save_path, save)

    loaded_save = load_apsave(save_path, md)
    assert loaded_save["location_checks"][(0, 1)] == {101}
    assert len(loaded_save["received_items"][(0, 2, True)]) == 1

    info = inspect_session(md_path, save_path)
    assert info["seed_name"] == "987654321"
    assert info["player_count"] == 2
    assert info["active_players"][0]["name"] == "Alice"
    assert info["active_players"][0]["checks_done"] == 1
    assert info["active_players"][0]["checks_total"] == 2
    assert info["active_players"][1]["items_received"] == 1


def test_cli_inspect_json_bridge(tmp_path: Path) -> None:
    md_path = tmp_path / "seed.archipelago"
    save_multidata(md_path, _sample_multidata())
    engine_root = Path(__file__).resolve().parents[1]
    proc = subprocess.run(
        [sys.executable, "-m", "acs_engine", "inspect", "--multidata", str(md_path)],
        cwd=str(engine_root),
        capture_output=True,
        text=True,
        check=True,
    )
    payload = json.loads(proc.stdout)
    assert payload["ok"] is True
    assert payload["result"]["seed_name"] == "987654321"
    assert len(payload["result"]["active_players"]) == 2
