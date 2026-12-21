#!/usr/bin/env python3
"""The fleet's signed delivery pointer (nixdeploy `stable.json`): verified by nixdeploy itself, and the infra revision it publishes.

`nixdeploy verify-release --release FILE --public-key KEY` is the receivers' own verification (ed25519 over the envelope's base64-decoded
payload, schema checks); only when it exits 0 is the payload of THE SAME FILE decoded here, so every byte read was verified. The revision a
host is published at is payload.deploymentSet.hosts.<host>.planes.<plane>.artifact.provenance.source.revision.

`fetch(...)` returns that revision only when it verifies and is not OLDER than the last one recorded in state_file (the caller's
is_ancestor(old, new) decides); the new revision is then recorded. Anything else raises.
"""
import base64
import json
import os
import re
import subprocess
import tempfile
import urllib.request


def verified_payload(body: bytes, public_key: str, nixdeploy: str = "nixdeploy") -> dict:
    with tempfile.NamedTemporaryFile(prefix="pointer-", suffix=".json") as handle:
        handle.write(body)
        handle.flush()
        result = subprocess.run([nixdeploy, "verify-release", "--release", handle.name, "--public-key", public_key],
                                stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=60)
        if result.returncode != 0:
            raise ValueError("the pointer does not verify: " + (result.stderr.strip().splitlines() or ["refused"])[-1][-200:])
        with open(handle.name, "rb") as verified:
            envelope = json.loads(verified.read())
    return json.loads(base64.b64decode(envelope["payload"], validate=True))


def revision(payload: dict, host: str, plane: str) -> str:
    value = payload["deploymentSet"]["hosts"][host]["planes"][plane]["artifact"]["provenance"]["source"]["revision"]
    if not re.fullmatch(r"[0-9a-f]{40}", value or ""):
        raise ValueError("the pointer names no exact revision")
    return value


def fetch(url, public_key, host, plane, state_file, is_ancestor, nixdeploy="nixdeploy"):
    with urllib.request.urlopen(url, timeout=60) as response:
        body = response.read(8 * 1024 * 1024)
    payload = verified_payload(body, public_key, nixdeploy)
    rev = revision(payload, host, plane)
    try:
        with open(state_file) as handle:
            last = json.load(handle).get("revision")
    except (OSError, ValueError):
        last = None
    if last and last != rev and not is_ancestor(last, rev):
        raise ValueError(f"the pointer's revision {rev} is not newer than the last one used ({last}): no run")
    with open(state_file + ".tmp", "w") as handle:
        json.dump({"revision": rev, "publishedAt": payload.get("publishedAt")}, handle)
    os.replace(state_file + ".tmp", state_file)
    return rev, payload.get("publishedAt")
