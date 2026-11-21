#!/usr/bin/env python3
"""Back up the DEPLOYED ai-router worker script + settings via the
Cloudflare API (vault-backed credential, never printed).

Writes:
  ai-router.backup-<YYYY-MM-DD>.js   deployed script source (rollback target)
  ai-router.settings-<YYYY-MM-DD>.json  worker settings (bindings, names only)

Usage: python3 backup-deployed-router.py
"""
import datetime
import json
import sys
import urllib.request

sys.path.insert(0, "/opt/muse/skills/custom-connector-setup/bin")
from dynamic_credentials import add_surrogate_to_request, read_json_response

sys.path.insert(0, "/home/hatch/workspace/custom-connectors/custom.legacy-cloudflare/bin")
import cf  # noqa: E402  (reuse API + ACCOUNT + req; no secrets printed)

SCRIPT = "ai-router"
HERE = "/home/hatch/workspace/free-stack/workers"


def req_raw(method, path):
    r = urllib.request.Request(cf.API + path, method=method)
    cf.add_surrogate_to_request(r, cf.CRED, allowed_hosts=cf.ALLOWED)
    with urllib.request.urlopen(r, timeout=120) as resp:
        return resp.read()


def main():
    stamp = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%d")
    settings = cf.req("GET", f"/accounts/{cf.ACCOUNT}/workers/scripts/{SCRIPT}/settings")
    if not settings.get("success"):
        print("settings fetch failed:", json.dumps(settings.get("errors", []))[:500])
        sys.exit(1)
    spath = f"{HERE}/ai-router.settings-{stamp}.json"
    with open(spath, "w", encoding="utf-8") as f:
        json.dump(settings.get("result", {}), f, indent=1, sort_keys=True)
        f.write("\n")
    bindings = settings.get("result", {}).get("bindings", [])
    print(f"settings -> {spath}")
    for b in bindings:
        print(f"  binding: {b.get('type')} {b.get('name')}"
              f"{' namespace=' + b.get('namespace_id', '')[:8] if b.get('namespace_id') else ''}")

    src = req_raw("GET", f"/accounts/{cf.ACCOUNT}/workers/scripts/{SCRIPT}")
    jpath = f"{HERE}/ai-router.backup-{stamp}.js"
    with open(jpath, "wb") as f:
        f.write(src)
    print(f"script -> {jpath} ({len(src)} bytes)")
    print("rollback: python3 cf.py deploy-worker ai-router "
          f"{jpath} '[{{\"type\":\"kv_namespace\",\"name\":\"LANES_KV\","
          "\"namespace_id\":\"12bdef850f5642f793fafebd1afe06bb\"}}]'")


if __name__ == "__main__":
    main()
