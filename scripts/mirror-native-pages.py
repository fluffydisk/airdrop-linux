#!/usr/bin/env python3
"""Carry forward the existing APT and RPM repositories during a Flatpak publish."""

import argparse
import bz2
from concurrent.futures import ThreadPoolExecutor
import gzip
import hashlib
import lzma
from pathlib import Path, PurePosixPath
import re
import subprocess
import urllib.parse
import xml.etree.ElementTree as ET

BASE = "https://fluffydisk.github.io/airdrop-linux/"
FINGERPRINT = "6513D70958397F60D3787A0CB93F4FC1E97CF3AE"


def fetch(root, name, checksum=None):
    if (not re.fullmatch(r"[a-zA-Z0-9._+/-]+", name)
            or name.startswith("/") or ".." in PurePosixPath(name).parts):
        raise ValueError(f"Unsafe repository path {name!r}")
    output = root / name
    output.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(["curl", "--fail", "--silent", "--show-error", "--location",
                    "--proto", "=https", "--retry", "5", "--max-time", "180",
                    BASE + urllib.parse.quote(name, safe="/"), "--output", output],
                   check=True)
    if checksum:
        algorithm, expected = checksum
        if algorithm not in {"sha256", "sha512"}:
            raise ValueError(f"Unexpected repository digest {algorithm}")
        with output.open("rb") as stream:
            actual = hashlib.file_digest(stream, algorithm).hexdigest()
        if actual != expected:
            raise ValueError(f"Checksum mismatch for {name}")
    return output


def verify(key, signature, data=None):
    args = ["gpgv", "--keyring", key, signature]
    if data:
        args.append(data)
    subprocess.run(args, check=True)


def mirror_apt(root, key):
    directory = "apt/dists/stable/"
    release = fetch(root, directory + "Release")
    signature = fetch(root, directory + "Release.gpg")
    verify(key, signature, release)
    inrelease = fetch(root, directory + "InRelease")
    cleartext = subprocess.check_output(
        ["gpgv", "--keyring", key, "--output", "-", inrelease]
    )
    if cleartext.splitlines() != release.read_bytes().splitlines():
        raise ValueError("APT signed metadata describes different package sets")
    block = re.search(r"^SHA256:\n((?:[ \t].+\n)+)", release.read_text(), re.MULTILINE)
    if not block:
        raise ValueError("APT Release does not include SHA-256 metadata")
    files = {}
    packages = {}
    for line in block[1].splitlines():
        digest, _, name = line.split()
        if name == "Release":
            continue
        path = fetch(root, directory + name, ("sha256", digest))
        files[name] = path
        if path.name != "Packages":
            continue
        for stanza in path.read_text().strip().split("\n\n"):
            values = dict(re.findall(r"^(Filename|SHA256): (.+)$", stanza, re.MULTILINE))
            if not values["Filename"].startswith("pool/"):
                raise ValueError("APT package is outside the pool")
            packages["apt/" + values["Filename"]] = ("sha256", values["SHA256"])
    if not packages or any(f"main/binary-{arch}/Packages" not in files
                           for arch in ("amd64", "arm64")):
        raise ValueError("APT repository baseline is incomplete")
    return packages


def decompress(path):
    if path.suffix == ".gz":
        return gzip.decompress(path.read_bytes())
    if path.suffix == ".xz":
        return lzma.decompress(path.read_bytes())
    if path.suffix == ".bz2":
        return bz2.decompress(path.read_bytes())
    if path.suffix == ".zst":
        return subprocess.check_output(["zstd", "-dc", path])
    return path.read_bytes()


def mirror_rpm(root, key, arch):
    directory = f"rpm/{arch}/"
    index = fetch(root, directory + "repodata/repomd.xml")
    signature = fetch(root, directory + "repodata/repomd.xml.asc")
    verify(key, signature, index)
    packages = {}
    for record in ET.parse(index).findall("./{*}data"):
        location = record.find("./{*}location").attrib["href"]
        checksum = record.find("./{*}checksum")
        path = fetch(root, directory + location, (checksum.attrib["type"], checksum.text))
        if record.attrib["type"] != "primary":
            continue
        for package in ET.fromstring(decompress(path)).findall("./{*}package"):
            name = package.find("./{*}location").attrib["href"]
            digest = package.find("./{*}checksum")
            packages[directory + name] = (digest.attrib["type"], digest.text)
    if not packages:
        raise ValueError(f"RPM repository baseline for {arch} is incomplete")
    return packages


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("public", type=Path)
    public = parser.parse_args().public.resolve()
    key = fetch(public, "airdrop-linux.gpg")
    identifiers = subprocess.check_output(
        ["gpg", "--batch", "--with-colons", "--show-keys", key], text=True
    ).splitlines()
    primary = [identifiers[index + 1].split(":")[9]
               for index, row in enumerate(identifiers) if row.startswith("pub:")]
    if primary != [FINGERPRINT]:
        raise ValueError("Unexpected public key for the package repositories")
    fetch(public, "airdrop-linux.asc")
    fetch(public, "index.md")
    (public / ".nojekyll").touch()
    packages = mirror_apt(public, key)
    for arch in ("x86_64", "aarch64"):
        packages.update(mirror_rpm(public, key, arch))
    with ThreadPoolExecutor(max_workers=4) as executor:
        list(executor.map(lambda item: fetch(public, *item), packages.items()))
    print(f"Verified and preserved {len(packages)} existing APT/RPM packages")


if __name__ == "__main__":
    main()
