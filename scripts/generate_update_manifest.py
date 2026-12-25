"""Generate SHA256SUMS, its Ed25519 signature, and update.json for a release.

The signing key is read from the UPDATE_SIGNING_KEY environment variable as a
PKCS#8 PEM Ed25519 private key. The matching public key is embedded in
rust/app/src/updater/feed.rs (EMBEDDED_PUBLIC_KEY_B64); keep both in sync when
rotating keys.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import sys
from datetime import datetime, timezone
from pathlib import Path
from urllib.parse import quote

from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

REPO = "ID-VerNe/PyClipboardHistory"
SIGNING_CONTEXT = "PyClipboardHistory release "


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def load_signing_key() -> Ed25519PrivateKey:
    pem = os.environ.get("UPDATE_SIGNING_KEY", "").strip()
    if not pem:
        raise SystemExit(
            "UPDATE_SIGNING_KEY is not set; configure the repository secret before releasing"
        )
    key = serialization.load_pem_private_key(pem.encode("utf-8"), password=None)
    if not isinstance(key, Ed25519PrivateKey):
        raise SystemExit("UPDATE_SIGNING_KEY must be an Ed25519 private key")
    return key


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--version", required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--dist-dir", required=True)
    parser.add_argument("--notes-file", required=True)
    args = parser.parse_args()

    dist = Path(args.dist_dir)
    installer_name = f"PyClipboardHistory-{args.version}-setup.exe"
    portable_name = f"PyClipboardHistory-{args.version}-portable-x64.zip"
    installer = dist / installer_name
    portable = dist / portable_name
    for asset in (installer, portable):
        if not asset.is_file():
            raise SystemExit(f"missing release asset: {asset}")

    installer_sha = sha256_file(installer)
    portable_sha = sha256_file(portable)
    sums = "".join(
        [
            f"{installer_sha}  {installer_name}\n",
            f"{portable_sha}  {portable_name}\n",
        ]
    )
    signing_key = load_signing_key()
    message = f"{SIGNING_CONTEXT}{args.version}\n{sums}".encode("utf-8")
    signature = signing_key.sign(message)
    try:
        signing_key.public_key().verify(signature, message)
    except InvalidSignature as exc:  # pragma: no cover - defensive self-check
        raise SystemExit(f"generated signature failed verification: {exc}") from exc
    sig_b64 = base64.b64encode(signature).decode("ascii")

    notes = Path(args.notes_file).read_text(encoding="utf-8").strip()
    update_url = f"https://github.com/{REPO}/releases/download/{quote(args.tag)}/"
    manifest = {
        "schema": 1,
        "version": args.version,
        "tag": args.tag,
        "published_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "html_url": f"https://github.com/{REPO}/releases/tag/{quote(args.tag)}",
        "notes": notes,
        "installer": {
            "name": installer_name,
            "size": installer.stat().st_size,
            "sha256": installer_sha,
            "url": update_url + quote(installer_name),
        },
        "portable": {
            "name": portable_name,
            "size": portable.stat().st_size,
            "sha256": portable_sha,
            "url": update_url + quote(portable_name),
        },
        "signed": {"sums": sums, "sig": sig_b64},
    }

    (dist / "SHA256SUMS").write_text(sums, encoding="utf-8", newline="\n")
    (dist / "SHA256SUMS.sig").write_text(sig_b64 + "\n", encoding="utf-8", newline="\n")
    (dist / "update.json").write_text(
        json.dumps(manifest, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
        newline="\n",
    )
    print(
        f"generated update.json for v{args.version}: "
        f"{installer_name} ({installer.stat().st_size} bytes, sha256 {installer_sha})"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())