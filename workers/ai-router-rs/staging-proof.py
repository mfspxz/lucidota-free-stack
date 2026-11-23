#!/usr/bin/env python3
"""Staging proof for ai-router-staging:
1. generate a fresh STAGING-ONLY ROUTER_KEY, set it as a secret on
   ai-router-staging (never printed; stored 0600 beside this script
   for later staging runs),
2. run the pinned keyless proof call and print status, the
   x-model-* headers, and a body excerpt.
Fallback pin: llm7/default if pollinations is unreachable.
"""
import json, os, secrets, sys, time, urllib.request, urllib.error
sys.path.insert(0, "/opt/muse/skills/custom-connector-setup/bin")
from dynamic_credentials import add_surrogate_to_request, read_json_response

API = "https://api.cloudflare.com/client/v4"
ACCOUNT = "243aabef9144fd3b8dd334cb19319e75"
SCRIPT = "ai-router-staging"
BASE = "https://ai-router-staging.cutecity.workers.dev"
KEYFILE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "staging-router-key.txt")

def set_secret(name, value):
    body = json.dumps({"name": name, "text": value, "type": "secret_text"}).encode()
    r = urllib.request.Request(API + f"/accounts/{ACCOUNT}/workers/scripts/{SCRIPT}/secrets",
                               data=body, method="PUT")
    r.add_header("Content-Type", "application/json")
    add_surrogate_to_request(r, "custom.cloudflare", allowed_hosts=["api.cloudflare.com"])
    with urllib.request.urlopen(r, timeout=60) as resp:
        out = read_json_response(resp)
    return out.get("success")

def proof_call(model, key):
    body = json.dumps({
        "model": model,
        "messages": [{"role": "user", "content": "Reply with exactly: OK"}],
        "max_tokens": 16,
    }).encode()
    r = urllib.request.Request(BASE + "/v1/chat/completions", data=body, method="POST")
    r.add_header("Content-Type", "application/json")
    r.add_header("Authorization", f"Bearer {key}")
    r.add_header("x-fail-closed", "true")
    try:
        with urllib.request.urlopen(r, timeout=150) as resp:
            return resp.status, dict(resp.headers), resp.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers or {}), e.read().decode("utf-8", "replace")

def main():
    key = "staging-" + secrets.token_hex(24)
    ok = set_secret("ROUTER_KEY", key)
    print("ROUTER_KEY set on ai-router-staging:", ok)
    if not ok:
        sys.exit(1)
    fd = os.open(KEYFILE, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as f:
        f.write(key + "\n")
    print("key stored (0600):", KEYFILE)
    time.sleep(5)
    for model in ("pollinations/openai", "llm7/default"):
        print(f"--- proof call: pinned {model} ---", flush=True)
        try:
            status, headers, body = proof_call(model, key)
        except Exception as e:
            print("transport error:", type(e).__name__, e, flush=True)
            continue
        print("status:", status)
        for h in ("x-model-requested", "x-model-pinned", "x-model-served", "x-model-substituted", "x-lane"):
            if h in {k.lower(): k for k in headers}:
                hk = {k.lower(): k for k in headers}[h]
                print(f"{h}: {headers[hk]}")
        print("x-model-substituted present:", any(k.lower() == "x-model-substituted" for k in headers))
        print("body excerpt:", body[:600].replace("\n", " "))
        if status == 200:
            break

if __name__ == "__main__":
    main()
