#!/usr/bin/env python3
"""pointer.py against a stub `nixdeploy` (standard library only), plus an optional
real-binary round-trip when the environment names one.

`verified_payload()` must invoke `<nixdeploy> verify-release --release <file>
--public-key <key>`, refuse a non-zero exit with "does not verify", and return the
decoded JSON payload on exit 0. `revision(payload, host, plane)` extracts the 40-hex
commit at deploymentSet.hosts[<host>].planes[<plane>].artifact.provenance.source.revision
and refuses malformed values with "names no exact revision". `fetch()` reads a
`file://` pointer, verifies it, and records {"revision", "publishedAt"} atomically,
accepting the same revision again and a newer one the caller's `is_ancestor` accepts,
and refusing any other different revision with "not newer" without touching state.

The stub is a small Python program written to a temporary directory; it exits 0 or 1
according to `STUB_MODE` in its environment and logs its argv to `STUB_LOG`, so this
file runs in milliseconds with no external dependency. For a real-binary test, set
NIXDEPLOY_BIN, NIXDEPLOY_POINTER_FILE, NIXDEPLOY_PUBLIC_KEY, NIXDEPLOY_HOST,
NIXDEPLOY_PLANE and NIXDEPLOY_REVISION (the external proof script does, with a
runtime-generated key); without them that one test is skipped.
"""
import base64
import importlib.util
import json
import os
import stat
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("pointer", os.path.join(HERE, "pointer.py"))
pointer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pointer)

KEY = "stub-public-key"
REV = "a" * 40
REV2 = "b" * 40
PUBLISHED_AT = "2026-08-03T12:00:00Z"
HOST = "host-a"
PLANE = "nixos"

STUB = r'''
import json
import os
import sys

args = sys.argv[1:]
log = os.environ.get("STUB_LOG")
if log:
    with open(log, "a") as handle:
        handle.write(json.dumps(args) + "\n")
if len(args) != 5 or args[0] != "verify-release" or args[1] != "--release" or args[3] != "--public-key":
    print("stub: unexpected argv " + repr(args), file=sys.stderr)
    sys.exit(2)
if not os.path.isfile(args[2]):
    print("stub: release file missing", file=sys.stderr)
    sys.exit(2)
if os.environ.get("STUB_MODE") == "fail":
    print("nixdeploy stub: refusing: verification failed", file=sys.stderr)
    sys.exit(1)
sys.exit(0)
'''


def payload_for(revision):
    return {
        "deploymentSetId": "sha256:" + "0" * 64,
        "publishedAt": PUBLISHED_AT,
        "deploymentSet": {
            "schemaVersion": 4,
            "hosts": {
                HOST: {
                    "planes": {
                        PLANE: {
                            "backend": "nixos",
                            "artifact": {
                                "target": "/nix/store/" + "a" * 32 + "-system",
                                "provenance": {"source": {"revision": revision}},
                            },
                        }
                    }
                }
            },
        },
    }


def envelope_body(payload):
    envelope = {
        "envelopeVersion": 1,
        "payload": base64.b64encode(json.dumps(payload).encode()).decode(),
        "signature": "stub-1:c2ln",
    }
    return json.dumps(envelope).encode()


class Stubbed(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.stub = os.path.join(self.dir.name, "nixdeploy")
        with open(self.stub, "w") as handle:
            handle.write("#!/usr/bin/env python3\n" + STUB)
        os.chmod(self.stub, os.stat(self.stub).st_mode | stat.S_IEXEC)
        self.log = os.path.join(self.dir.name, "stub.log")
        self._saved = {k: os.environ.get(k) for k in ("STUB_MODE", "STUB_LOG")}
        os.environ["STUB_LOG"] = self.log
        os.environ.pop("STUB_MODE", None)
        self.addCleanup(self._restore)

    def _restore(self):
        for key, value in self._saved.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value

    def logged_argv(self):
        with open(self.log) as handle:
            return [json.loads(line) for line in handle if line.strip()]

    def test_verified_payload_invokes_nixdeploy_and_returns_payload(self):
        payload = payload_for(REV)
        got = pointer.verified_payload(envelope_body(payload), KEY, nixdeploy=self.stub)
        self.assertEqual(got, payload)
        calls = self.logged_argv()
        self.assertEqual(len(calls), 1)
        argv = calls[0]
        self.assertEqual(argv[0], "verify-release")
        self.assertEqual(argv[1], "--release")
        self.assertTrue(argv[2].endswith(".json"))
        self.assertEqual(argv[3], "--public-key")
        self.assertEqual(argv[4], KEY)

    def test_verified_payload_refuses_nonzero_exit(self):
        os.environ["STUB_MODE"] = "fail"
        with self.assertRaisesRegex(ValueError, "does not verify"):
            pointer.verified_payload(envelope_body(payload_for(REV)), KEY, nixdeploy=self.stub)
        with self.assertRaisesRegex(ValueError, "verification failed"):
            pointer.verified_payload(envelope_body(payload_for(REV)), KEY, nixdeploy=self.stub)

    def test_revision_extracts_the_exact_revision(self):
        self.assertEqual(pointer.revision(payload_for(REV), HOST, PLANE), REV)

    def test_revision_refuses_malformed_values(self):
        for bad in ("abc", "g" * 40, "A" * 40, "", None, "a" * 39, "a" * 41):
            with self.subTest(bad=bad):
                with self.assertRaisesRegex(ValueError, "names no exact revision"):
                    pointer.revision(payload_for(bad), HOST, PLANE)

    def write_pointer(self, name, revision):
        path = os.path.join(self.dir.name, name)
        with open(path, "wb") as handle:
            handle.write(envelope_body(payload_for(revision)))
        return "file://" + path

    def test_fetch_records_revision_and_published_at(self):
        url = self.write_pointer("stable.json", REV)
        state = os.path.join(self.dir.name, "state.json")
        rev, published_at = pointer.fetch(url, KEY, HOST, PLANE, state, lambda old, new: True, nixdeploy=self.stub)
        self.assertEqual((rev, published_at), (REV, PUBLISHED_AT))
        with open(state) as handle:
            self.assertEqual(json.load(handle), {"revision": REV, "publishedAt": PUBLISHED_AT})
        self.assertFalse(os.path.exists(state + ".tmp"))

    def test_fetch_accepts_same_revision_again_and_newer_when_ancestor(self):
        state = os.path.join(self.dir.name, "state.json")
        url = self.write_pointer("stable.json", REV)
        pointer.fetch(url, KEY, HOST, PLANE, state, lambda old, new: False, nixdeploy=self.stub)
        # The same revision again: fine even when is_ancestor says no.
        self.assertEqual(pointer.fetch(url, KEY, HOST, PLANE, state, lambda old, new: False, nixdeploy=self.stub)[0], REV)
        # A different, newer revision: fine when is_ancestor accepts it.
        url2 = self.write_pointer("stable2.json", REV2)
        self.assertEqual(pointer.fetch(url2, KEY, HOST, PLANE, state, lambda old, new: True, nixdeploy=self.stub)[0], REV2)
        with open(state) as handle:
            self.assertEqual(json.load(handle)["revision"], REV2)

    def test_fetch_refuses_not_newer_without_overwriting_state(self):
        state = os.path.join(self.dir.name, "state.json")
        with open(state, "w") as handle:
            json.dump({"revision": REV2, "publishedAt": PUBLISHED_AT}, handle)
        with open(state, "rb") as handle:
            before = handle.read()
        url = self.write_pointer("stable.json", REV)
        with self.assertRaisesRegex(ValueError, "not newer"):
            pointer.fetch(url, KEY, HOST, PLANE, state, lambda old, new: False, nixdeploy=self.stub)
        with open(state, "rb") as handle:
            self.assertEqual(handle.read(), before)

    def test_fetch_refuses_unverified_pointer_without_state(self):
        os.environ["STUB_MODE"] = "fail"
        state = os.path.join(self.dir.name, "state.json")
        url = self.write_pointer("stable.json", REV)
        with self.assertRaisesRegex(ValueError, "does not verify"):
            pointer.fetch(url, KEY, HOST, PLANE, state, lambda old, new: True, nixdeploy=self.stub)
        self.assertFalse(os.path.exists(state))


class RealBinary(unittest.TestCase):
    def test_real_binary_round_trip_when_configured(self):
        binary = os.environ.get("NIXDEPLOY_BIN")
        pointer_file = os.environ.get("NIXDEPLOY_POINTER_FILE")
        key = os.environ.get("NIXDEPLOY_PUBLIC_KEY")
        host = os.environ.get("NIXDEPLOY_HOST", HOST)
        plane = os.environ.get("NIXDEPLOY_PLANE", PLANE)
        want = os.environ.get("NIXDEPLOY_REVISION")
        if not (binary and pointer_file and key and want):
            self.skipTest("real-binary pointer test not configured (set NIXDEPLOY_BIN et al.)")
        with open(pointer_file, "rb") as handle:
            body = handle.read()
        payload = pointer.verified_payload(body, key, nixdeploy=binary)
        self.assertEqual(pointer.revision(payload, host, plane), want)
        envelope = json.loads(body)
        raw = bytearray(base64.b64decode(envelope["payload"]))
        raw[10] ^= 1
        envelope["payload"] = base64.b64encode(bytes(raw)).decode()
        with self.assertRaisesRegex(ValueError, "does not verify"):
            pointer.verified_payload(json.dumps(envelope).encode(), key, nixdeploy=binary)


if __name__ == "__main__":
    unittest.main()
