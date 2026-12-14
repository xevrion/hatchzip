"""Tests for packaging/update-manifests.py, offline.

    python3 -I -m unittest discover packaging/tests

The real manifests are copied to a temporary folder and the script is pointed
at the copy. urlopen is replaced, so the old release's .sha256 files and both
source archives come from this file, and the new release's .sha256 files from
a temporary --sha256-dir, as in the release workflow.
"""

import hashlib
import importlib.util
import io
import json
import re
import shutil
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

PACKAGING = Path(__file__).resolve().parent.parent
NEW = "99.0.0"
DATE = "2031-02-03"


def load_script():
    spec = importlib.util.spec_from_file_location("update_manifests", PACKAGING / "update-manifests.py")
    module = importlib.util.module_from_spec(spec)
    # Keeps a __pycache__ out of packaging/.
    with mock.patch.object(sys, "dont_write_bytecode", True):
        spec.loader.exec_module(module)
    return module


def fake_hash(label: str) -> str:
    return hashlib.sha256(label.encode()).hexdigest()


class UpdateManifestsTest(unittest.TestCase):
    def setUp(self):
        self.script = load_script()
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name) / "packaging"
        for name in ["aur", "chocolatey", "homebrew", "scoop", "snap", "winget"]:
            shutil.copytree(PACKAGING / name, self.root / name)

        s = self.script
        s.FIXED_FILES = [self.root / p.relative_to(s.PACKAGING) for p in s.FIXED_FILES]
        s.SCOOP = self.root / s.SCOOP.relative_to(s.PACKAGING)
        s.WINGET = self.root / s.WINGET.relative_to(s.PACKAGING)
        s.PACKAGING = self.root
        self.old = json.loads(s.SCOOP.read_text())["version"]
        self.assertNotEqual(self.old, NEW)

        # The source archive's checksum is of the archive itself, so the copy
        # gets the checksum of the stand-in archive the fake download serves.
        self.old_source = f"source of {self.old}".encode()
        self.new_source = f"source of {NEW}".encode()
        real_source = self.find(r"(?m)^sha256sums=\('([0-9a-f]{64})'\)", "aur/hatchzip/PKGBUILD")
        for path in self.root.rglob("*"):
            if path.is_file() and real_source in path.read_text():
                path.write_text(path.read_text().replace(real_source, hashlib.sha256(self.old_source).hexdigest()))

        self.old_hashes = self.manifest_hashes()
        self.new_hashes = {asset: fake_hash(f"{NEW} {asset}") for asset in s.ASSETS}
        self.sha256_dir = Path(tmp.name) / "dist"
        self.sha256_dir.mkdir()
        for asset, digest in self.new_hashes.items():
            (self.sha256_dir / f"{asset}.sha256").write_text(f"{digest}  {asset}\n")

        self.urls = []
        patcher = mock.patch("urllib.request.urlopen", self.urlopen)
        patcher.start()
        self.addCleanup(patcher.stop)

    def find(self, pattern: str, rel: str, group: int = 1) -> str:
        match = re.search(pattern, (self.root / rel).read_text())
        self.assertIsNotNone(match, f"{pattern} not found in {rel}")
        return match.group(group).lower()

    def manifest_hashes(self) -> dict[str, str]:
        """What the copied manifests say each old download's checksum is."""
        formula = (self.root / "homebrew/Formula/hatchzip.rb").read_text()
        hashes = {
            asset: digest
            for asset, digest in re.findall(r'url ".*/([^/"]+)"\s+sha256 "([0-9a-f]{64})"', formula)
        }
        hashes["hatchzip-x86_64-windows.zip"] = json.loads(self.script.SCOOP.read_text())["architecture"]["64bit"]["hash"]
        hashes["HatchZip-aarch64.dmg"] = self.find(r'arm:\s+"([0-9a-f]{64})"', "homebrew/Casks/hatchzip.rb")
        hashes["HatchZip-x86_64.dmg"] = self.find(r'intel:\s+"([0-9a-f]{64})"', "homebrew/Casks/hatchzip.rb")
        hashes["HatchZip-x64-setup.exe"] = self.find(r"checksum64\s+= '([0-9a-f]{64})'", "chocolatey/tools/chocolateyinstall.ps1")
        hashes["hatchzip_amd64.deb"] = self.find(
            r"sha256sums_x86_64=\('[0-9a-f]{64}'\s+'([0-9a-f]{64})'\)", "aur/hatchzip-bin/PKGBUILD"
        )
        self.assertEqual(sorted(hashes), sorted(self.script.ASSETS))
        return hashes

    def urlopen(self, request, timeout=None):
        url = request.full_url
        self.urls.append(url)
        for version, source in [(self.old, self.old_source), (NEW, self.new_source)]:
            if url == f"https://github.com/xevrion/hatchzip/archive/refs/tags/v{version}.tar.gz":
                return io.BytesIO(source)
        prefix = f"https://github.com/xevrion/hatchzip/releases/download/v{self.old}/"
        if url.startswith(prefix) and url.endswith(".sha256"):
            asset = url[len(prefix) : -len(".sha256")]
            return io.BytesIO(f"{self.old_hashes[asset]} *{asset}\n".encode())
        raise AssertionError(f"unexpected download {url}")

    def run_script(self, *extra: str) -> None:
        argv = ["update-manifests.py", f"v{NEW}", "--sha256-dir", str(self.sha256_dir), "--date", DATE, *extra]
        with mock.patch.object(sys, "argv", argv), mock.patch("sys.stdout", io.StringIO()):
            self.script.main()

    def read(self, rel: str) -> str:
        return (self.root / rel).read_text()

    def test_winget_folder_renamed(self):
        self.run_script()
        winget = self.root / "winget/manifests/x/Xevrion/HatchZip"
        self.assertFalse((winget / self.old).exists())
        self.assertEqual(
            sorted(p.name for p in (winget / NEW).iterdir()),
            ["Xevrion.HatchZip.installer.yaml", "Xevrion.HatchZip.locale.en-US.yaml", "Xevrion.HatchZip.yaml"],
        )
        installer = (winget / NEW / "Xevrion.HatchZip.installer.yaml").read_text()
        self.assertIn(f"PackageVersion: {NEW}\n", installer)
        self.assertIn(f"ReleaseDate: {DATE}\n", installer)
        self.assertIn(f"/download/v{NEW}/HatchZip-x64-setup.exe\n", installer)
        self.assertIn(f"InstallerSha256: {self.new_hashes['HatchZip-x64-setup.exe'].upper()}\n", installer)

    def test_scoop(self):
        self.run_script()
        scoop = json.loads(self.read("scoop/hatchzip.json"))
        self.assertEqual(scoop["version"], NEW)
        x64 = scoop["architecture"]["64bit"]
        self.assertEqual(x64["hash"], self.new_hashes["hatchzip-x86_64-windows.zip"])
        self.assertTrue(x64["url"].endswith(f"/download/v{NEW}/hatchzip-x86_64-windows.zip"))

    def test_scoop_keeps_the_license(self):
        before = json.loads(self.read("scoop/hatchzip.json"))
        self.run_script()
        after = json.loads(self.read("scoop/hatchzip.json"))
        self.assertEqual(after["license"], before["license"])
        self.assertEqual(after["notes"], before["notes"])
        self.assertIn("Freeware", after["license"]["identifier"])
        self.assertTrue(any("LICENSE-UNRAR" in line for line in after["notes"]))

    def test_homebrew_formula(self):
        self.run_script()
        formula = self.read("homebrew/Formula/hatchzip.rb")
        pairs = re.findall(r'url "(.*)"\s+sha256 "([0-9a-f]{64})"', formula)
        self.assertEqual(len(pairs), 4)
        for url, digest in pairs:
            asset = url.rsplit("/", 1)[1]
            self.assertEqual(url, f"https://github.com/xevrion/hatchzip/releases/download/v{NEW}/{asset}")
            self.assertEqual(digest, self.new_hashes[asset])

    def test_homebrew_cask(self):
        self.run_script()
        cask = self.read("homebrew/Casks/hatchzip.rb")
        self.assertIn(f'version "{NEW}"', cask)
        self.assertIn(f'arm:   "{self.new_hashes["HatchZip-aarch64.dmg"]}"', cask)
        self.assertIn(f'intel: "{self.new_hashes["HatchZip-x86_64.dmg"]}"', cask)

    def test_homebrew_core(self):
        self.run_script()
        core = self.read("homebrew/core/hatchzip.rb")
        self.assertIn(f'url "https://github.com/xevrion/hatchzip/archive/refs/tags/v{NEW}.tar.gz"', core)
        self.assertIn(f'sha256 "{hashlib.sha256(self.new_source).hexdigest()}"', core)

    def test_chocolatey(self):
        self.run_script()
        self.assertIn(f"<version>{NEW}</version>", self.read("chocolatey/hatchzip.nuspec"))
        install = self.read("chocolatey/tools/chocolateyinstall.ps1")
        self.assertIn(f"/download/v{NEW}/HatchZip-x64-setup.exe'", install)
        self.assertIn(f"checksum64     = '{self.new_hashes['HatchZip-x64-setup.exe']}'", install)

    def test_aur(self):
        self.run_script()
        source = hashlib.sha256(self.new_source).hexdigest()
        pkgbuild = self.read("aur/hatchzip/PKGBUILD")
        self.assertIn(f"pkgver={NEW}\n", pkgbuild)
        self.assertIn("pkgrel=1\n", pkgbuild)
        self.assertIn(f"sha256sums=('{source}')", pkgbuild)
        srcinfo = self.read("aur/hatchzip/.SRCINFO")
        self.assertIn(f"\tpkgver = {NEW}\n", srcinfo)
        self.assertIn(f"\tsha256sums = {source}\n", srcinfo)

        tarball = self.new_hashes["hatchzip-x86_64-linux.tar.gz"]
        deb = self.new_hashes["hatchzip_amd64.deb"]
        pkgbuild = self.read("aur/hatchzip-bin/PKGBUILD")
        self.assertIn(f"pkgver={NEW}\n", pkgbuild)
        self.assertRegex(pkgbuild, rf"sha256sums_x86_64=\('{tarball}'\s+'{deb}'\)")
        srcinfo = self.read("aur/hatchzip-bin/.SRCINFO")
        self.assertIn(f"\tpkgver = {NEW}\n", srcinfo)
        self.assertIn(f"\tsha256sums_x86_64 = {tarball}\n\tsha256sums_x86_64 = {deb}\n", srcinfo)

    def test_old_version_gone(self):
        self.run_script()
        for path in self.root.rglob("*"):
            if path.is_file():
                self.assertNotRegex(path.read_text(), rf"(?<![0-9.]){re.escape(self.old)}(?![0-9]|\.[0-9])", path)
        self.assertNotIn(f"https://github.com/xevrion/hatchzip/releases/download/v{NEW}/", "".join(self.urls))

    def test_unmatched_checksum_stops_before_writing(self):
        install = self.root / "chocolatey/tools/chocolateyinstall.ps1"
        stray = fake_hash("not a download")
        install.write_text(install.read_text() + f"# {stray}\n")
        before = {p: p.read_bytes() for p in self.root.rglob("*") if p.is_file()}

        with self.assertRaises(SystemExit) as raised:
            self.run_script()
        message = str(raised.exception.code)
        self.assertIn("chocolatey/tools/chocolateyinstall.ps1", message)
        self.assertIn(stray, message)
        self.assertIn(f"belongs to no download of {self.old}", message)
        self.assertEqual(before, {p: p.read_bytes() for p in self.root.rglob("*") if p.is_file()})

    def test_unreadable_sha256_file(self):
        bad = self.sha256_dir / "hatchzip_amd64.deb.sha256"
        bad.write_text("not a checksum  hatchzip_amd64.deb\n")
        with self.assertRaises(SystemExit) as raised:
            self.run_script()
        self.assertEqual(raised.exception.code, f"update-manifests: no SHA-256 in {bad}")


if __name__ == "__main__":
    unittest.main()
