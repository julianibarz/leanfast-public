# Verdict receipts (v1)

The gateway optionally signs accepted and rejected verdicts with Ed25519. Faults,
shadow keys (even without skipped checks), and batches with skipped checks never
receive receipts. A full 40-hex `env_commit` and the gateway's saved 64-hex content
SHA-256 are required. The completed result must also carry a full `content_sha256`
(supplied by the gateway worker); the signed hash always comes from the saved row.
When signing is enabled, ineligible results contain a short
`receipt_skipped` reason. Signing is off when no valid seed is available; invalid
or unreadable seeds are logged without key material and never fail gateway startup.

## Signed bytes

`result.receipt` is `{record, sig, key_id, seq}`. `record` is a **JSON string**;
the signature is over exactly its UTF-8 bytes. `sig` is standard padded base64
of the 64-byte signature. Never parse and reserialize `record` before verifying.
Serialization uses compact `serde_json::to_string` with its default sorted object
keys, recursively, without `preserve_order`. Numeric values are integers. A unit
test asserts canonical key order so enabling that feature fails the test suite.

The complete signed field list is:

```
v, alg, key_id, seq, job_id, batch_id, client_batch_id, path, sha256, bytes,
git_blob, env_commit, snapshot_commit, prereqs, lts_check_commit, toolchain,
engine, leanfast_release, checker_sha256, parity, checks, verdict, failed_check,
attempt, issued, expires
```

`v` is 1; `alg` is `ed25519`. `key_id` is the first 16 lowercase hex characters
of SHA-256 of the raw 32-byte public key. `seq` increases in the receipts table.
The gateway supplies job/batch IDs, client batch ID, path, submitted content hash
and byte count, attempt count and the persisted finish time (`issued`, Unix
seconds). `expires` is `issued + LTS_RECEIPT_TTL_S` (default 7776000, 90 days).
All other fields come from the checker; absent metadata is explicitly null.
`git_blob` is a 40-hex Git blob ID or null; `checks` is an array of strings or
null when absent. `prereqs` is an array of `{module, path, blob}` strings, sorted
by module, or null when parsing or lookup fails. It lists only direct OMA header
imports; Mathlib and FormalConjectures dependencies are covered by the environment
and toolchain. OMA module names are resolved by reversing the snapshot builder's
mapping against the pinned snapshot tree; collisions are null, never guessed.
Prerequisite metadata above 256 KiB becomes null to preserve the checker output cap.
`git_blob` hashes submitted bytes before any guard or audit insertion.
`toolchain` is `lean-4.33.1-819816b2`; `leanfast_release` is the release basename
only when Lean runs with that engine, otherwise null. The root-owned checker
configuration `/srv/lts/lts_check_commit` supplies `lts_check_commit`, or null.

Receipts contain paths and hashes, never submitted file text or checker logs.
They are created in the same transaction as the result and event. Later job reads
return the original record string and signature. Receipts have no job foreign key
and survive the usual job/batch purge. An hourly janitor separately removes receipt
rows older than `LTS_RECEIPT_KEEP_DAYS` (default 90 days). Receipt expiry and server
retention are independent; retain a downloaded receipt if it is needed later.

## Keys and rotation

Generate a cryptographically random **raw 32-byte Ed25519 seed on the server**.
Keep it at `/etc/lts/verdict-ed25519.key`, owned by root, mode 0400. It never
leaves the box; only public keys are published. The provided systemd drop-in uses:

```ini
[Service]
LoadCredential=verdict-key:/etc/lts/verdict-ed25519.key
```

The gateway reads `$CREDENTIALS_DIRECTORY/verdict-key` once at startup.
`LTS_RECEIPT_KEY_FILE` overrides this path for tests. Any size other than exactly
32 bytes disables signing with an error log. Never put the seed in an environment
variable, a repository, an API response, or logs. The drop-in should be installed
only after provisioning the key: systemd itself requires the LoadCredential source
to exist even though the gateway can start with receipts disabled.

For rotation, generate a fresh seed on the box, replace the root-owned file, and
restart the service. Keep earlier public keys in `LTS_RECEIPT_OLD_PUBKEYS`, a
comma-separated list of `key_id:base64pub`. Fingerprints and public key encodings
are validated; malformed entries are ignored with a generic log message. Publish
old public keys for as long as their receipts may be verified. No old private seed
is needed. Rotation does not reset the database sequence.

## Retrieval and offline verification

Unsigned `GET /v1/receipt-key` returns
`{"alg":"ed25519","current":"<key_id>","keys":[{"key_id":"...","pub_b64":"..."}]}`.
It returns 404 `{"error":"receipts off"}` when signing is disabled. Obtain this
key set through a trusted channel and save it as `PUBKEYS.json`; an attacker who
can replace both a receipt and its trusted public keys can forge verification.

Save the exact `result.receipt` object as `RECEIPT.json`. Alternatively retrieve
`GET /v1/receipts/{seq}` using the same HMAC headers and request signing as job
reads. The response adds `job_id` to the receipt object. It is visible only to
the batch owner's API key or a configured read grant, including after job purge;
other keys and missing sequences receive 404. Public key discovery is the only
new unsigned route. Health is unchanged.

With either PyNaCl or cryptography already installed:

```sh
python3 lts-api/receipts/verify_receipt.py PUBKEYS.json RECEIPT.json
python3 lts-api/receipts/verify_receipt.py PUBKEYS.json RECEIPT.json --file proof.lean
python3 lts-api/receipts/verify_receipt.py PUBKEYS.json RECEIPT.json --now 1800000000
```

The verifier performs no network access. It checks version, algorithm, key ID,
public key fingerprint, exact record signature, matching envelope sequence, and
`expires > now`. With `--file`, both SHA-256 and Git blob SHA-1 must match the
exact file bytes; a null `git_blob` cannot pass this additional check. Success
prints the parsed record followed by `OK` and exits 0; failures explain the reason
and exit 1. It tries PyNaCl first and falls back to cryptography if unavailable.

After adding the Rust dependencies, regenerate Cargo.lock once without `--locked`
on a machine with the Rust toolchain, then run `cargo test` and retain the lockfile.
