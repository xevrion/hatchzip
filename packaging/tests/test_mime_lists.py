"""Every package's desktop entry and metainfo list the same file types.

    python3 -I -m unittest discover packaging/tests

"Open with" comes from the desktop entry, software centres read the
metainfo. The deb, rpm and AppImage ship packaging/linux as is. Flatpak and
snap build without RAR support and replace the desktop entry's MimeType with
`desktop-file-edit --set-value`, so their lists are the shared one without
the RAR types. The AUR source package filters the shared files at install time.
"""

import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

PACKAGING = Path(__file__).resolve().parent.parent
RAR = {"application/vnd.rar", "application/x-rar", "application/x-rar-compressed"}


def unique(types, where):
    seen = set()
    for t in types:
        if t in seen:
            raise AssertionError(f"{where} lists {t} twice")
        seen.add(t)
    return seen


def desktop_types(path):
    text = path.read_text()
    (line,) = re.findall(r"^MimeType=(.*)$", text, re.M)
    return unique([t for t in line.split(";") if t], path.name)


def set_value_types(path):
    (value,) = re.findall(r"--set-key=MimeType\s*\\?\s*--set-value='([^']*)'", path.read_text())
    return unique([t for t in value.split(";") if t], path.name)


def metainfo_types(path):
    return unique(re.findall(r"<mediatype>([^<]+)</mediatype>", path.read_text()), path.name)


class MimeLists(unittest.TestCase):
    def test_linux_desktop_and_metainfo_agree(self):
        desktop = desktop_types(PACKAGING / "linux/io.github.xevrion.hatchzip.desktop")
        metainfo = metainfo_types(PACKAGING / "linux/io.github.xevrion.hatchzip.metainfo.xml")
        self.assertEqual(desktop, metainfo)
        self.assertLessEqual(RAR, desktop)

    @unittest.skipUnless(sys.platform == "linux", "the PKGBUILD uses GNU install and sed")
    def test_aur_source_package_does_not_advertise_rar(self):
        # Run only package(), with empty stand-ins for the build outputs.
        recipe = PACKAGING / "aur/hatchzip/PKGBUILD"
        (version,) = re.findall(r"^pkgver=(.+)$", recipe.read_text(), re.M)
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / f"hatchzip-{version}"
            shutil.copytree(PACKAGING / "linux", src / "packaging/linux")
            for name in (
                "LICENSE-MIT", "LICENSE-APACHE",
                "target/release/hatchzip", "target/release/hatchzip-gui",
                "generated/hatchzip.1", "generated/hatchzip.bash",
                "generated/_hatchzip", "generated/hatchzip.fish",
            ):
                path = src / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.touch()
            subprocess.run(
                ["bash", "-ec", 'source "$1"; pkgdir="$PWD/pkg"; package', "bash", recipe],
                cwd=tmp, check=True,
            )
            share = Path(tmp) / "pkg/usr/share"
            desktop = share / "applications/io.github.xevrion.hatchzip.desktop"
            metainfo = share / "metainfo/io.github.xevrion.hatchzip.metainfo.xml"
            expected = desktop_types(PACKAGING / "linux" / desktop.name) - RAR
            self.assertEqual(desktop_types(desktop), expected)
            self.assertEqual(metainfo_types(metainfo), expected)
            self.assertNotRegex(desktop.read_text(), r"(?m)^Keywords=.*\brar;")
            self.assertNotRegex(metainfo.read_text(), r"<li>Reads [^<]*\bRAR\b")

    def test_flatpak_and_snap_list_the_shared_types_without_rar(self):
        shared = desktop_types(PACKAGING / "linux/io.github.xevrion.hatchzip.desktop") - RAR
        lists = {
            "flatpak desktop entry": set_value_types(PACKAGING / "flatpak/io.github.xevrion.hatchzip.yml"),
            "flatpak metainfo": metainfo_types(PACKAGING / "flatpak/io.github.xevrion.hatchzip.metainfo.xml"),
            "snap desktop entry": set_value_types(PACKAGING / "snap/snapcraft.yaml"),
        }
        for name, types in lists.items():
            with self.subTest(name):
                self.assertEqual(types, shared)


if __name__ == "__main__":
    unittest.main()
