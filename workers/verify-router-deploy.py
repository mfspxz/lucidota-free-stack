#!/usr/bin/env python3
"""Verify a deployed ai-router: settings intact, /health pool visible,
then live calls proving adaptive selection (short -> fast model,
dense -> 550b, long-form -> 550b without a 502).

Auth: reads ~/workspace/keys/ROUTER_KEY in-process, never prints it.
Usage: python3 verify-router-deploy.py [--skip-long]
"""
import json
import sys
import time
import urllib.request
import urllib.error

sys.path.insert(0, "/home/hatch/workspace/custom-connectors/custom.legacy-cloudflare/bin")
import cf  # noqa: E402

BASE = "https://ai-router.cutecity.workers.dev"
UA = ("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 "
      "(KHTML, like Gecko) Chrome/126.0 Safari/537.36")
KEY_FILE = "/home/hatch/workspace/keys/ROUTER_KEY"


def bearer():
    with open(KEY_FILE) as f:
        return f.read().strip()


def call(method, path, data=None, timeout=240):
    req = urllib.request.Request(BASE + path, data=data, method=method)
    req.add_header("User-Agent", UA)
    req.add_header("Authorization", "Bearer " + bearer())
    if data:
        req.add_header("Content-Type", "application/json")
    req.add_header("x-fail-closed", "true")
    t0 = time.time()
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            body = resp.read()
            return {"status": resp.status, "elapsed": time.time() - t0,
                    "x-lane": resp.headers.get("x-lane"),
                    "x-model": resp.headers.get("x-model"),
                    "body": body}
    except urllib.error.HTTPError as e:
        return {"status": e.code, "elapsed": time.time() - t0,
                "x-lane": e.headers.get("x-lane"),
                "x-model": e.headers.get("x-model"),
                "body": e.read()}


def chat(payload):
    return call("POST", "/v1/chat/completions",
                data=json.dumps(payload).encode())


def summarize(name, r):
    try:
        d = json.loads(r["body"])
        ch = (d.get("choices") or [{}])[0]
        msg = ch.get("message") or {}
        content = msg.get("content") or ""
        finish = ch.get("finish_reason")
        usage = d.get("usage") or {}
    except Exception:
        content, finish, usage = "", None, {}
        d = {}
    print(f"[{name}] HTTP {r['status']} elapsed={r['elapsed']:.1f}s "
          f"x-lane={r['x-lane']} x-model={r['x-model']} "
          f"finish={finish} content_len={len(content)} "
          f"usage={usage}")
    if content:
        print(f"  content[:120]: {content[:120]!r}")
    if r["status"] != 200:
        print(f"  error body: {r['body'][:500]!r}")
    return {"name": name, "status": r["status"], "elapsed": round(r["elapsed"], 1),
            "x_lane": r["x-lane"], "x_model": r["x-model"], "finish": finish,
            "content_len": len(content), "usage": usage}


def main():
    skip_long = "--skip-long" in sys.argv
    print("== settings after deploy ==")
    s = cf.req("GET", f"/accounts/{cf.ACCOUNT}/workers/scripts/ai-router/settings")
    for b in s.get("result", {}).get("bindings", []):
        print(f"  binding: {b.get('type')} {b.get('name')}")

    print("== /health ==")
    h = call("GET", "/health")
    print(f"HTTP {h['status']} elapsed={h['elapsed']:.1f}s")
    d = json.loads(h["body"])
    nv = d.get("lanes", {}).get("nvidia", {})
    print(f"nvidia: configured={nv.get('configured')} healthy={nv.get('healthy')} "
          f"model={nv.get('model')} rpmLimit={nv.get('rpmLimit')}")
    for m in nv.get("models", []):
        print(f"  pool: {m['model']} ok={m['ok']} fail={m['fail']} "
              f"cooldown={m['inCooldown']}")
    results = {"health_nvidia_models": [m["model"] for m in nv.get("models", [])],
               "health_configured": nv.get("configured")}

    print("== live calls (x-fail-closed) ==")
    r1 = summarize("short", chat({
        "model": "ignored",
        "messages": [{"role": "user", "content": "Reply with exactly the word OK and nothing else."}],
        "max_tokens": 128, "temperature": 0}))
    dense_prompt = ("Context document. " * 1000).strip() + "\n\nReply with exactly the word OK and nothing else."
    r2 = summarize("dense-prompt", chat({
        "model": "ignored",
        "messages": [{"role": "user", "content": dense_prompt}],
        "max_tokens": 128, "temperature": 0}))
    results["calls"] = [r1, r2]
    if not skip_long:
        r3 = summarize("long-form", chat({
            "model": "ignored",
            "messages": [{"role": "user", "content": "Write a detailed 1500-word technical essay about how database indexes work, covering B-trees, hash indexes, and LSM trees. Be thorough and use the full length."}],
            "max_tokens": 8192, "temperature": 0.7}))
        results["calls"].append(r3)
    with open("/tmp/router-verify-2026-11-19.json", "w") as f:
        json.dump(results, f, indent=1)
    print("results -> /tmp/router-verify-2026-11-19.json")


if __name__ == "__main__":
    main()
