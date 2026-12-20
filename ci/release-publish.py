#!/usr/bin/env python3
"""Publish the sysX release for a single admitted commit."""

import argparse
import datetime
import hashlib
import json
import os
from pathlib import Path
import re
import ssl
import sys
import urllib.error
import urllib.parse
import urllib.request
import uuid


API = "https://git.home.arpa/api/v1/repos/HOMESERVERSLTD/sysX/releases"
CA_URL = "http://192.168.123.1:7100/v1/trust/ca-bundle"
BINARIES = ("sysx", "sysx-compiler", "sysxd")


def digest(data):
    return hashlib.sha256(data).hexdigest()


def required(value, label, pattern=None):
    if not value or (pattern and not re.fullmatch(pattern, value)):
        raise ValueError(f"invalid or missing {label}")
    return value


def metadata(value, path):
    return value if value is not None else Path(path).read_text(encoding="utf-8").strip()


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


class Forgejo:
    def __init__(self, token):
        with urllib.request.urlopen(CA_URL, timeout=30) as response:
            ca = response.read().decode("utf-8")
        context = ssl.create_default_context(cadata=ca)
        self.opener = urllib.request.build_opener(
            NoRedirect(), urllib.request.HTTPSHandler(context=context)
        )
        self.token = token

    def request(self, url, method="GET", data=None, content_type=None, missing=False):
        parsed = urllib.parse.urlsplit(url)
        if parsed.scheme != "https" or parsed.netloc != "git.home.arpa":
            raise ValueError("refusing non-Forgejo URL")
        headers = {"Authorization": "token " + self.token, "Accept": "application/json"}
        if content_type:
            headers["Content-Type"] = content_type
        request = urllib.request.Request(url, data=data, headers=headers, method=method)
        try:
            with self.opener.open(request, timeout=120) as response:
                return response.read()
        except urllib.error.HTTPError as error:
            if missing and error.code == 404:
                return None
            raise RuntimeError(f"Forgejo {method} failed: HTTP {error.code}") from None

    def json(self, url, method="GET", payload=None, missing=False):
        data = None if payload is None else json.dumps(payload).encode("utf-8")
        result = self.request(url, method, data, "application/json" if data else None, missing)
        return None if result is None else json.loads(result)

    def assets(self, release_id):
        return self.json(f"{API}/{release_id}/assets?limit=100")

    def upload(self, release_id, name, content):
        boundary = "sysx-" + uuid.uuid4().hex
        body = (
            f'--{boundary}\r\nContent-Disposition: form-data; name="attachment"; '
            f'filename="{name}"\r\nContent-Type: application/octet-stream\r\n\r\n'
        ).encode("ascii") + content + f"\r\n--{boundary}--\r\n".encode("ascii")
        self.request(f"{API}/{release_id}/assets?name={urllib.parse.quote(name)}", "POST", body,
                     f"multipart/form-data; boundary={boundary}")

    def verify_assets(self, release_id, expected):
        assets = self.assets(release_id)
        by_name = {}
        for asset in assets:
            by_name.setdefault(asset["name"], []).append(asset)
        if set(by_name) != set(expected) or any(len(items) != 1 for items in by_name.values()):
            raise RuntimeError("release assets missing, duplicated, or unexpected")
        for name, data in expected.items():
            actual = self.request(by_name[name][0]["browser_download_url"])
            if digest(actual) != digest(data):
                raise RuntimeError(f"release asset digest mismatch: {name}")


def publish(forge, sha, payloads):
    tag = "sha-" + sha
    release = forge.json(f"{API}/tags/{tag}", missing=True)
    if release is not None:
        if release.get("target_commitish") != sha or release.get("tag_name") != tag:
            raise RuntimeError("existing release identity mismatch")
        flags = [asset for asset in forge.assets(release["id"]) if asset["name"] == "release.flag"]
        if len(flags) != 1:
            raise RuntimeError("existing release flag missing or duplicated")
        existing_flag = forge.request(flags[0]["browser_download_url"])
        existing_timestamp = json.loads(existing_flag).get("flagged_at")
        if not isinstance(existing_timestamp, str):
            raise RuntimeError("existing release flag has no timestamp")
        datetime.datetime.strptime(existing_timestamp, "%Y-%m-%dT%H:%M:%SZ")
        expected_flag = json.loads(payloads["release.flag"])
        expected_flag["flagged_at"] = existing_timestamp
        expected_bytes = (json.dumps(expected_flag, indent=2) + "\n").encode("utf-8")
        if digest(existing_flag) != digest(expected_bytes):
            raise RuntimeError("existing release.flag digest mismatch")
        payloads["release.flag"] = expected_bytes
        forge.verify_assets(release["id"], payloads)
        if release.get("draft"):
            raise RuntimeError("existing release is a draft")
        print(f"identical release {tag} already exists")
        return

    release = forge.json(API, "POST", {
        "tag_name": tag,
        "target_commitish": sha,
        "name": "sysX " + sha[:8],
        "body": "sysX release for " + sha,
        "draft": True,
        "prerelease": False,
    })
    if release.get("tag_name") != tag or release.get("target_commitish") != sha:
        raise RuntimeError("created release identity mismatch")
    release_id = release["id"]
    for name in (*BINARIES, "SHA256SUMS", "release.flag"):
        forge.upload(release_id, name, payloads[name])
    forge.verify_assets(release_id, payloads)
    release = forge.json(f"{API}/{release_id}", "PATCH", {"draft": False})
    if (release.get("draft") or release.get("tag_name") != tag
            or release.get("target_commitish") != sha):
        raise RuntimeError("release publication readback failed")

    releases = []
    page = 1
    while True:
        batch = forge.json(f"{API}?limit=50&page={page}")
        releases.extend(item for item in batch if re.fullmatch(r"sha-[0-9a-f]{40}", item.get("tag_name", ""))
                        and not item.get("draft"))
        if len(batch) < 50:
            break
        page += 1
    releases.sort(key=lambda item: (item["created_at"], item["id"]), reverse=True)
    for old in releases[20:]:
        forge.request(f"{API}/{old['id']}", "DELETE")
    print(f"published release {tag}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--out-dir", type=Path, default=Path(".release"))
    parser.add_argument("--bin-dir", type=Path, default=Path("target/release"))
    parser.add_argument("--commit-sha", default=os.environ.get("CI_COMMIT_SHA"))
    parser.add_argument("--pipeline-url", default=os.environ.get("CI_PIPELINE_URL"))
    parser.add_argument("--rustc-version")
    parser.add_argument("--env-sha")
    args = parser.parse_args()

    sha = required(args.commit_sha, "commit SHA", r"[0-9a-f]{40}")
    pipeline = required(args.pipeline_url, "pipeline URL")
    rustc = required(metadata(args.rustc_version, ".release/rustc-version"), "rustc version", r"[0-9]+\.[0-9]+\.[0-9]+")
    env_sha = required(metadata(args.env_sha, ".release/env-sha"), "environment SHA", r"[0-9a-f]{64}")
    payloads = {name: (args.bin_dir / name).read_bytes() for name in BINARIES}
    sums = "".join(f"{digest(payloads[name])}  {name}\n" for name in BINARIES).encode("utf-8")
    flag = {
        "schema": "estate.release-flag.v1",
        "component": "sysX",
        "source_sha": sha,
        "flagged_at": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "pipeline_url": pipeline,
        "env_sha": env_sha,
        "rustc_version": rustc,
        "sha256": digest(sums),
    }
    payloads["SHA256SUMS"] = sums
    payloads["release.flag"] = (json.dumps(flag, indent=2) + "\n").encode("utf-8")
    args.out_dir.mkdir(parents=True, exist_ok=True)
    for name in ("SHA256SUMS", "release.flag"):
        (args.out_dir / name).write_bytes(payloads[name])
    if args.dry_run:
        print(f"dry-run release {sha}: {args.out_dir}")
        return
    token = required(os.environ.get("FORGEJO_TOKEN"), "FORGEJO_TOKEN")
    publish(Forgejo(token), sha, payloads)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, RuntimeError, urllib.error.URLError) as error:
        print(f"release-publish: {error}", file=sys.stderr)
        sys.exit(1)
