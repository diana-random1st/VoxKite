#!/usr/bin/env python3
# @s5d:component comp.headset-dictation
"""Start or end a dictation of VoxKite, as the headset button does."""
import json
import pathlib
import urllib.error
import urllib.request

FILE = pathlib.Path.home() / "Library/Application Support/DianaVoice/server.json"

if not FILE.exists():
    raise SystemExit(f"VoxKite is not running: there is no {FILE}")
server = json.loads(FILE.read_text())
request = urllib.request.Request(
    f"http://127.0.0.1:{server['port']}/dictation/toggle",
    method="POST",
    headers={"Authorization": "Bearer " + server["token"]},
)
# The call stays on this Mac, whatever proxy is set.
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
try:
    with opener.open(request, timeout=5) as answer:
        print(answer.status, "accepted")
except urllib.error.HTTPError as e:
    raise SystemExit(f"{e.code} {e.read().decode()}")
except urllib.error.URLError as e:
    raise SystemExit(f"VoxKite does not answer: {e.reason}")
