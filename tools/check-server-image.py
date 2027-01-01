#!/usr/bin/env python3
"""Who owns the files of the sync server's image, for every platform in it: exit 1, naming them, when it is wrong.

    docker buildx build ... -o type=oci,dest=image,tar=false .
    tools/check-server-image.py image --platform linux/amd64,linux/arm64

The server runs as uid 10001, so /data must be that user's: a new Docker volume takes the owner of the image's folder,
and with another one the server can't save anything (images 0.21.1 to 0.23.0, which belonged to the Mac account that
built them). Everything else must belong to root or to a user the image knows. It reads the layers, so nothing runs and
no platform is emulated. Standard library only; tools/push-server-image.sh calls it before it pushes.
"""

import argparse
import json
import os
import posixpath
import sys
import tarfile

DATA = "data"
DATA_UID = 10001
# belongs to root, whoever else the image has
SYSTEM = ("bin", "boot", "etc", "lib", "lib32", "lib64", "libx32", "opt", "root", "sbin", "srv", "usr")
SHOWN = 8


class Wrong(Exception):
    """The image can't be read, or isn't what it should be."""


def under(path, folder):
    return path == folder or path.startswith(folder + "/")


class Image:
    """An OCI layout in a folder."""

    def __init__(self, path):
        self.path = path

    def blob(self, digest):
        algorithm, _, value = digest.partition(":")
        return self.file("blobs", algorithm, value)

    def file(self, *name):
        try:
            return open(os.path.join(self.path, *name), "rb")
        except OSError as e:
            raise Wrong(f"not an OCI image layout: {e}") from e

    def json(self, digest):
        with self.blob(digest) as f:
            return json.load(f)

    def platforms(self):
        """`(linux/arm64, manifest)` for each platform."""
        with self.file("index.json") as f:
            todo = json.load(f)["manifests"]
        while todo:
            entry = todo.pop(0)
            content = self.json(entry["digest"])
            if "manifests" in content:
                todo = content["manifests"] + todo
                continue
            # (provenance and the like, stored beside the platforms)
            if (entry.get("platform") or {}).get("os") == "unknown":
                continue
            config = self.json(content["config"]["digest"])
            yield f"{config.get('os')}/{config.get('architecture')}", content, config

    def files(self, manifest):
        """The owner of every file, `path -> tar entry`, and /etc/passwd, once the layers are laid over each other."""
        files, passwd = {}, b""
        for layer in manifest["layers"]:
            try:
                with self.blob(layer["digest"]) as f, tarfile.open(fileobj=f, mode="r|*") as t:
                    here = {}
                    for e in t:
                        path = posixpath.normpath(e.name.lstrip("/"))
                        folder, name = posixpath.split(path)
                        if name.startswith(".wh."):
                            # removes what lower layers have: a folder's content, or the file and all below it
                            gone = folder if name == ".wh..wh..opq" else posixpath.join(folder, name[4:])
                            keep = gone if name == ".wh..wh..opq" else None
                            files = {p: v for p, v in files.items() if p == keep or not (under(p, gone) or gone == "")}
                            continue
                        here[path] = e
                        if path == "etc/passwd" and e.isreg():
                            passwd = t.extractfile(e).read()
                    files.update(here)
            except (OSError, EOFError, tarfile.TarError) as e:
                raise Wrong(f"can't read the layer {layer['digest']} ({layer.get('mediaType')}): {e}") from e
        return files, passwd.decode("utf-8", "replace")


def problems(files, passwd, user):
    """What is wrong with one platform's files, as lines to print."""
    users = {}
    for line in passwd.splitlines():
        f = line.split(":")
        if len(f) > 2 and f[2].isdigit():
            users[f[0]] = int(f[2])
    out = []
    name = (user or "root").split(":")[0]
    uid = int(name) if name.isdigit() else users.get(name)
    if uid != DATA_UID:
        out.append(f"the server runs as {name} (uid {uid}), not as uid {DATA_UID}")
    data = files.get(DATA)
    if data is None or not data.isdir():
        out.append(f"there is no /{DATA} folder")
    elif data.uid != DATA_UID:
        out.append(f"/{DATA} belongs to {data.uid}:{data.gid}, not to uid {DATA_UID}")
    elif data.mode & 0o700 != 0o700:
        out.append(f"/{DATA} can't be written by its owner (mode {data.mode:o})")
    known = {0, *users.values()}
    bad = sorted(
        p for p, e in files.items() if not under(p, DATA) and e.uid != 0 and (e.uid not in known or any(under(p, s) for s in SYSTEM))
    )
    out += [f"/{p} belongs to {files[p].uid}:{files[p].gid}, not to root" for p in bad[:SHOWN]]
    if len(bad) > SHOWN:
        out.append(f"... and {len(bad) - SHOWN} more")
    return out


def check(path, wanted):
    """Print the verdict on each platform; are they all right, and all there?"""
    image, seen, ok = Image(path), set(), True
    for platform, manifest, config in image.platforms():
        seen.add(platform)
        files, passwd = image.files(manifest)
        found = problems(files, passwd, (config.get("config") or {}).get("User"))
        if found:
            ok = False
            print(f"{platform}: WRONG", *found, sep="\n   ", file=sys.stderr)
        else:
            print(f"{platform}: /{DATA} belongs to uid {DATA_UID}, the system's files to root")
    missing = [p for p in wanted if p not in seen]
    if missing or not seen:
        ok = False
        print(f"not in the image: {', '.join(missing) or 'any platform'}", file=sys.stderr)
    return ok


def main():
    a = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    a.add_argument("image", help="an OCI layout in a folder (`docker buildx build -o type=oci,dest=...,tar=false`)")
    a.add_argument("--platform", default="", help="the platforms that must be in it, comma-separated")
    a = a.parse_args()
    try:
        ok = check(a.image, [p for p in a.platform.split(",") if p])
    except (Wrong, KeyError, ValueError) as e:
        print(f"{a.image}: {type(e).__name__ + ': ' if not isinstance(e, Wrong) else ''}{e}", file=sys.stderr)
        ok = False
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
