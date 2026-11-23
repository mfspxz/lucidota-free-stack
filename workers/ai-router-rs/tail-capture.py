#!/usr/bin/env python3
"""Create a Workers tail session for ai-router-staging (approval on
record 2026-11-23), probe /health + one chat route while connected,
print every tail event, then delete the session. Never prints
credentials."""
import asyncio, json, subprocess, sys, threading, time
sys.path.insert(0, "/opt/muse/skills/custom-connector-setup/bin")
from dynamic_credentials import add_surrogate_to_request, read_json_response
import urllib.request

API = "https://api.cloudflare.com/client/v4"
ACCOUNT = "243aabef9144fd3b8dd334cb19319e75"
SCRIPT = "ai-router-staging"
BASE = "https://ai-router-staging.cutecity.workers.dev"

def req(method, path, data=None):
    r = urllib.request.Request(API + path, data=data, method=method)
    if data is not None:
        r.add_header("Content-Type", "application/json")
    add_surrogate_to_request(r, "custom.cloudflare", allowed_hosts=["api.cloudflare.com"])
    with urllib.request.urlopen(r, timeout=60) as resp:
        return read_json_response(resp)

def probe():
    time.sleep(3)
    for i in range(3):
        for args in (
            ["curl", "-sS", "-m", "20", "-o", "/dev/null", "-w",
             "probe GET /health -> %{http_code}\n", BASE + "/health"],
            ["curl", "-sS", "-m", "30", "-o", "/dev/null", "-w",
             "probe POST /v1/chat/completions -> %{http_code}\n",
             "-X", "POST", "-H", "Content-Type: application/json",
             "-d", '{"model":"pollinations/openai","messages":[{"role":"user","content":"hi"}]}',
             BASE + "/v1/chat/completions"],
        ):
            try:
                p = subprocess.run(args, capture_output=True, text=True, timeout=40)
                print(p.stdout.strip() or p.stderr.strip(), flush=True)
            except Exception as e:
                print("probe error:", e, flush=True)
        time.sleep(2)

def main():
    out = req("POST", f"/accounts/{ACCOUNT}/workers/scripts/{SCRIPT}/tails", data=b"{}")
    if not out.get("success"):
        print("tail create failed:", json.dumps(out.get("errors", []))[:500]); sys.exit(1)
    res = out["result"]
    tid, url = res["id"], res["url"]
    print(f"tail session {tid} expires {res.get('expires_at')}", flush=True)
    from urllib.parse import urlparse
    print("tail url host:", urlparse(url).hostname, flush=True)

    async def run():
        import os, websockets
        proxy = os.environ.get("https_proxy") or os.environ.get("HTTPS_PROXY")
        try:
            ws = await websockets.connect(url, max_size=None, proxy=proxy, open_timeout=30, compression=None)
        except Exception as e:
            resp = getattr(e, "response", None)
            if resp is not None:
                print("handshake rejection status:", resp.status_code, flush=True)
                print("handshake rejection headers:", dict(resp.headers), flush=True)
                body = getattr(resp, "body", b"") or b""
                print("handshake rejection body:", body[:1000], flush=True)
            raise
        async with ws:
            threading.Thread(target=probe, daemon=True).start()
            deadline = time.time() + 35
            while time.time() < deadline:
                try:
                    msg = await asyncio.wait_for(ws.recv(), timeout=max(1, deadline - time.time()))
                except asyncio.TimeoutError:
                    break
                print("TAIL:", msg if isinstance(msg, str) else msg.decode("utf-8", "replace"), flush=True)
    try:
        asyncio.run(run())
    finally:
        try:
            d = req("DELETE", f"/accounts/{ACCOUNT}/workers/scripts/{SCRIPT}/tails/{tid}")
            print("tail deleted:", d.get("success"), flush=True)
        except Exception as e:
            print("tail delete error:", e, flush=True)

if __name__ == "__main__":
    main()
