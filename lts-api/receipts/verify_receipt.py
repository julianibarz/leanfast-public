#!/usr/bin/env python3
"""Verify an lts-api receipt offline using PyNaCl or cryptography."""

import argparse
import base64
import hashlib
import json
import sys
import time


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate JSON key: " + key)
        result[key] = value
    return result


def invalid_number(value):
    raise ValueError("invalid JSON number: " + value)


def parse_json(text):
    return json.loads(text, object_pairs_hook=unique_object, parse_constant=invalid_number)


def decode_b64(value, length, name):
    if not isinstance(value, str):
        raise ValueError(name + " must be base64 text")
    decoded = base64.b64decode(value, validate=True)
    if len(decoded) != length:
        raise ValueError(name + " has the wrong length")
    return decoded


def verify_signature(public, signature, message):
    try:
        from nacl.exceptions import BadSignatureError
        from nacl.signing import VerifyKey
    except ImportError:
        try:
            from cryptography.exceptions import InvalidSignature
            from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PublicKey
        except ImportError:
            raise ValueError("install PyNaCl or cryptography to verify Ed25519 signatures") from None
        try:
            Ed25519PublicKey.from_public_bytes(public).verify(signature, message)
        except InvalidSignature:
            raise ValueError("invalid signature") from None
    else:
        try:
            VerifyKey(public).verify(message, signature)
        except BadSignatureError:
            raise ValueError("invalid signature") from None


def integer_numbers(value):
    if isinstance(value, float):
        return False
    if isinstance(value, dict):
        return all(integer_numbers(v) for v in value.values())
    if isinstance(value, list):
        return all(integer_numbers(v) for v in value)
    return True


def verify(public_keys, receipt, file_path=None, now=None):
    if not isinstance(public_keys, dict) or public_keys.get("alg") != "ed25519":
        raise ValueError("public key algorithm must be ed25519")
    if not isinstance(receipt, dict) or not isinstance(receipt.get("record"), str):
        raise ValueError("receipt.record must be the original JSON string")
    # The signature covers these exact bytes, never a serialization of the parsed object.
    message = receipt["record"].encode("utf-8")
    record = parse_json(receipt["record"])
    if not isinstance(record, dict) or record.get("alg") != "ed25519" or type(record.get("v")) is not int or record["v"] != 1:
        raise ValueError("unsupported receipt version or algorithm")
    if not integer_numbers(record):
        raise ValueError("receipt contains a floating point number")
    key_id = record.get("key_id")
    if not isinstance(key_id, str) or receipt.get("key_id") != key_id:
        raise ValueError("receipt key_id mismatch")
    if (type(record.get("seq")) is not int or record["seq"] < 1
            or type(receipt.get("seq")) is not int or receipt["seq"] != record["seq"]):
        raise ValueError("receipt sequence mismatch")
    keys = public_keys.get("keys")
    if not isinstance(keys, list) or any(not isinstance(k, dict) for k in keys):
        raise ValueError("public keys must be an array of key objects")
    known = [k for k in keys if k.get("key_id") == key_id]
    if len(known) != 1:
        raise ValueError("unknown or ambiguous key_id")
    public = decode_b64(known[0].get("pub_b64"), 32, "public key")
    if hashlib.sha256(public).hexdigest()[:16] != key_id:
        raise ValueError("public key fingerprint mismatch")
    signature = decode_b64(receipt.get("sig"), 64, "signature")
    verify_signature(public, signature, message)
    if type(record.get("expires")) is not int or record["expires"] <= (time.time() if now is None else now):
        raise ValueError("receipt expired or missing integer expires")
    if file_path is not None:
        with open(file_path, "rb") as submitted:
            submitted.seek(0, 2)
            size = submitted.tell()
            submitted.seek(0)
            sha256 = hashlib.sha256()
            blob = hashlib.sha1(b"blob " + str(size).encode("ascii") + b"\0")
            for chunk in iter(lambda: submitted.read(1 << 20), b""):
                sha256.update(chunk)
                blob.update(chunk)
        if record.get("sha256") != sha256.hexdigest():
            raise ValueError("file sha256 mismatch")
        if record.get("git_blob") != blob.hexdigest():
            raise ValueError("file git_blob mismatch (or unavailable)")
    return record


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pubkeys", metavar="PUBKEYS.json")
    parser.add_argument("receipt", metavar="RECEIPT.json")
    parser.add_argument("--file", metavar="F")
    parser.add_argument("--now", type=int, metavar="T", help="verification time in Unix seconds")
    args = parser.parse_args()
    try:
        with open(args.pubkeys, encoding="utf-8") as source:
            public_keys = parse_json(source.read())
        with open(args.receipt, encoding="utf-8") as source:
            receipt = parse_json(source.read())
        record = verify(public_keys, receipt, args.file, args.now)
    except (OSError, ValueError, TypeError, KeyError, UnicodeError) as error:
        print("FAIL: " + str(error), file=sys.stderr)
        return 1
    print(json.dumps(record, ensure_ascii=False, sort_keys=True, indent=2))
    print("OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
