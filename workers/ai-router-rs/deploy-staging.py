#!/usr/bin/env python3
"""Deploy ai-router-staging ONLY (modules format, bindings []).

Rebuilds the multipart upload the transport-gate lane used:
metadata {main_module: shim.mjs, compatibility_date, bindings: []}
plus flat-named modules — shim.mjs (re-exports ./index.js),
index.js, index_bg.wasm. Production `ai-router` is never touched:
the script name is a constant in this file.
"""
import json, sys, urllib.request, uuid
sys.path.insert(0, "/opt/muse/skills/custom-connector-setup/bin")
from dynamic_credentials import add_surrogate_to_request, read_json_response

API = "https://api.cloudflare.com/client/v4"
ACCOUNT = "243aabef9144fd3b8dd334cb19319e75"
SCRIPT = "ai-router-staging"
BASE = "/home/hatch/workspace/free-stack/workers/ai-router-rs/build"

SHIM = b'export * from "./index.js";\nexport { default } from "./index.js";\n'

def multipart(parts):
    boundary = "----hatch" + uuid.uuid4().hex
    out = b""
    for name, filename, ctype, data in parts:
        out += f"--{boundary}\r\n".encode()
        out += f'Content-Disposition: form-data; name="{name}"; filename="{filename}"\r\n'.encode()
        out += f"Content-Type: {ctype}\r\n\r\n".encode()
        out += data + b"\r\n"
    out += f"--{boundary}--\r\n".encode()
    return boundary, out

def main():
    metadata = {
        "main_module": "shim.mjs",
        "compatibility_date": "2026-10-01",
        "bindings": [],
    }
    parts = [
        ("metadata", "metadata.json", "application/json", json.dumps(metadata).encode()),
        ("shim.mjs", "shim.mjs", "application/javascript+module", SHIM),
        ("index.js", "index.js", "application/javascript+module", open(f"{BASE}/index.js", "rb").read()),
        ("index_bg.wasm", "index_bg.wasm", "application/wasm", open(f"{BASE}/index_bg.wasm", "rb").read()),
    ]
    boundary, body = multipart(parts)
    r = urllib.request.Request(
        API + f"/accounts/{ACCOUNT}/workers/scripts/{SCRIPT}",
        data=body, method="PUT",
    )
    r.add_header("Content-Type", f"multipart/form-data; boundary={boundary}")
    add_surrogate_to_request(r, "custom.cloudflare", allowed_hosts=["api.cloudflare.com"])
    with urllib.request.urlopen(r, timeout=180) as resp:
        out = read_json_response(resp)
    print("success:", out.get("success"))
    if not out.get("success"):
        print(json.dumps(out.get("errors", []))[:1000]); sys.exit(1)
    res = out.get("result") or {}
    print("script:", res.get("id"), "| modified:", res.get("modified_on"), "| deployment:", res.get("deployment_id"))

if __name__ == "__main__":
    main()
