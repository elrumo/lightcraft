"""tools/check-server-image.py on small made-up images. Nothing is built and nothing is pushed.

    python3 -m unittest discover -s tools -p 'test_check_server_image.py'
"""

import contextlib
import hashlib
import importlib.util
import io
import json
import os
import tarfile
import tempfile
import unittest

SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "check-server-image.py")
spec = importlib.util.spec_from_file_location("check_server_image", SCRIPT)
check_server_image = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check_server_image)

PASSWD = b"root:x:0:0::/root:/bin/sh\n_apt:x:42:65534::/nonexistent:/bin/false\nlightcraft:x:10001:999::/data:/bin/sh\n"
BASE = [("etc", 0, None), ("etc/passwd", 0, PASSWD), ("var/lib/apt/lists/partial", 42, None), ("usr/bin/passwd", 0, b"x")]
GOOD = [("data", 10001, None), ("usr/local/bin/lightcraft-server", 0, b"program")]


def layer(files, mode=0o755):
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w:gz") as t:
        for name, uid, content in files:
            e = tarfile.TarInfo(name)
            e.uid, e.mode = uid, mode
            if content is None:
                e.type = tarfile.DIRTYPE
            else:
                e.size = len(content)
            t.addfile(e, io.BytesIO(content or b""))
    return out.getvalue()


class CheckServerImageTest(unittest.TestCase):
    def verdict(self, platforms, wanted=("linux/amd64", "linux/arm64"), user="lightcraft"):
        """The check of an image with these layers for each platform: `(right, what it printed)`."""
        with tempfile.TemporaryDirectory() as root:
            os.makedirs(os.path.join(root, "blobs", "sha256"))

            def blob(data):
                data = data if isinstance(data, bytes) else json.dumps(data).encode()
                name = hashlib.sha256(data).hexdigest()
                with open(os.path.join(root, "blobs", "sha256", name), "wb") as f:
                    f.write(data)
                return {"digest": f"sha256:{name}", "size": len(data)}

            entries = []
            for platform, layers in platforms.items():
                system, arch = platform.split("/")
                config = blob({"os": system, "architecture": arch, "config": {"User": user}})
                entries.append({**blob({"config": config, "layers": [blob(x) for x in layers]}), "platform": {"os": system, "architecture": arch}})
            entries.append({**blob({"config": blob({}), "layers": []}), "platform": {"os": "unknown", "architecture": "unknown"}})
            with open(os.path.join(root, "index.json"), "w") as f:
                json.dump({"manifests": [blob({"manifests": entries})]}, f)
            out = io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
                return check_server_image.check(root, list(wanted)), out.getvalue()

    def both(self, *layers, **more):
        return self.verdict({"linux/amd64": layers, "linux/arm64": layers}, **more)

    def test_a_right_image_passes(self):
        ok, said = self.both(layer(BASE), layer(GOOD))
        self.assertTrue(ok, said)

    def test_files_of_the_account_that_built_it_are_refused(self):
        forge = [("data", 501, None), ("etc", 501, None), ("etc/passwd", 501, PASSWD), ("usr/local/bin/lightcraft-server", 501, b"x")]
        ok, said = self.both(layer(BASE), layer(forge))
        self.assertFalse(ok)
        for path in ("/data belongs to 501:0, not to uid 10001", "/etc/passwd belongs to 501", "/usr/local/bin/lightcraft-server belongs to 501"):
            self.assertIn(path, said)

    def test_one_wrong_platform_is_enough(self):
        ok, said = self.verdict({"linux/amd64": [layer(BASE), layer(GOOD)], "linux/arm64": [layer(BASE), layer([("data", 0, None)])]})
        self.assertFalse(ok)
        self.assertIn("linux/arm64: WRONG", said)
        self.assertNotIn("linux/amd64: WRONG", said)

    def test_a_missing_platform_is_refused(self):
        ok, said = self.verdict({"linux/amd64": [layer(BASE), layer(GOOD)]})
        self.assertFalse(ok)
        self.assertIn("not in the image: linux/arm64", said)
        self.assertFalse(self.verdict({}, wanted=())[0], "an image without any platform")

    def test_the_upper_layer_decides(self):
        self.assertTrue(self.both(layer([*BASE, ("data", 501, None)]), layer(GOOD))[0])
        self.assertFalse(self.both(layer(BASE), layer(GOOD), layer([("data", 501, None)]))[0])
        self.assertFalse(self.both(layer(BASE), layer(GOOD), layer([(".wh.data", 0, b"")]))[0], "/data was removed")
        wrong = layer([("usr/share/x", 501, None), ("usr/share/x/y", 501, b"")])
        self.assertFalse(self.both(layer(BASE), wrong, layer(GOOD))[0])
        self.assertTrue(self.both(layer(BASE), wrong, layer([*GOOD, ("usr/share/.wh.x", 0, b"")]))[0], "removed again")
        self.assertTrue(self.both(layer(BASE), wrong, layer([*GOOD, ("usr/share/x", 0, None), ("usr/share/x/.wh..wh..opq", 0, b"")]))[0], "emptied")

    def test_data_must_be_a_folder_its_owner_can_write_in(self):
        self.assertFalse(self.both(layer(BASE), layer(GOOD[1:]))[0])
        self.assertFalse(self.both(layer(BASE), layer(GOOD, mode=0o555))[0])
        self.assertFalse(self.both(layer(BASE), layer([("data", 10001, b"a file")]))[0])

    def test_the_server_must_run_as_that_user(self):
        self.assertFalse(self.both(layer(BASE), layer(GOOD), user="")[0])
        self.assertFalse(self.both(layer(BASE), layer(GOOD), user="nobody")[0])
        self.assertTrue(self.both(layer(BASE), layer(GOOD), user="10001:999")[0])

    def test_a_damaged_layer_is_an_error_not_a_pass(self):
        with self.assertRaises(check_server_image.Wrong):
            self.both(layer(BASE), layer(GOOD)[:40])


if __name__ == "__main__":
    unittest.main()
