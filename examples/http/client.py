"""Exercise all eight HTTP v2 endpoints with the Python standard library.

Start `cargo run --release -p server`, then run:
    python examples/http/client.py [http://localhost:8080]

Set PELAGIC_SERVER_AUTH_TOKEN if required. See docs/guide/http.md.
"""

import json
import os
import sys
import urllib.error
import urllib.request
from pathlib import Path

CASES = Path(__file__).resolve().parent.parent / "cases"
SERVER = sys.argv[1].rstrip("/") if len(sys.argv) > 1 else "http://localhost:8080"


def post(case, operation):
    model = json.loads(case)["model"]
    path = f"/v2/{model}/{operation}"
    headers = {"Content-Type": "application/json"}
    token = os.environ.get("PELAGIC_SERVER_AUTH_TOKEN")
    if token:
        headers["Authorization"] = f"Bearer {token}"
    request = urllib.request.Request(SERVER + path, data=case, headers=headers)
    try:
        with urllib.request.urlopen(request, timeout=130) as response:
            return response.read() if operation == "run" else json.load(response)
    except urllib.error.HTTPError as error:
        sys.exit(f"{path}: HTTP {error.code}: {error.read().decode()}")


bellhop = (CASES / "bellhop/field-g/field-g.json").read_bytes()
kraken = (CASES / "kraken/pekeris/pekeris.json").read_bytes()
Path("results").mkdir(exist_ok=True)
for case in (bellhop, kraken):
    print("validate:", post(case, "validate"))
    result = post(case, "field")
    for block in result["frequencies"]:
        field = block["field"]
        # Both examples use a rectilinear grid. First source, first depth, last range.
        pressure = complex(field["pressure_real"][0][0][-1], field["pressure_imaginary"][0][0][-1])
        print(f"{result['model']} {block['frequency_hz']:g} Hz, {field['receiver_range_m'][-1]:g} m: "
              f"|p| = {abs(pressure):.3e}")
    # These two downloads are small. For large cases stream the response to disk.
    output = Path("results") / f"http-{result['model']}.h5"
    output.write_bytes(post(case, "run"))
    print("wrote", output)

arrivals_case = json.loads(bellhop)
arrivals_case["bellhop"]["run"] = "arrivals"
arrivals = post(json.dumps(arrivals_case).encode(), "arrivals")["frequencies"][0]
for receiver in arrivals["sources"][0]["receivers"]:
    if receiver["arrivals"]:
        first = min(a["travel_time_s"] for a in receiver["arrivals"])
        print(f"First arrival at {receiver['range_m']:g} m after {first:.3f} s")
        break

for block in post(kraken, "modes")["frequencies"]:
    for profile in block["profiles"]:
        speeds = profile["modes"]["phase_speed_mps"]
        print(f"{block['frequency_hz']:g} Hz, profile at {profile['range_m']:g} m: {len(speeds)} modes")
