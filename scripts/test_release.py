"""Local release regression tests: temporary Git remotes and a fake GitHub API."""

import copy
import hashlib
import io
import json
import os
from pathlib import Path
import plistlib
import tarfile
import tempfile
import unittest
from unittest.mock import patch
import zipfile

from release import (
    CASK,
    CASK_RENAMES,
    LEGACY_CASK,
    Publisher,
    archive_checksum,
    linux_archive_checksum,
    release_plan,
    render_cask,
    run,
)


class FakeGitHub:
    def __init__(self):
        self.items = []
        self.archives = {}
        self.uploads = 0
        self.publications = 0
        self.latest = None
        self.stale_listing = False
        self.asset_visibility_delay = 0
        self.release_reads = 0

    def releases(self):
        return [] if self.stale_listing else copy.deepcopy(self.items)

    def create_draft(self, tag, source):
        release = {"id": len(self.items) + 1, "tag_name": tag,
                   "draft": True, "prerelease": False, "assets": []}
        self.items.append(release)
        return copy.deepcopy(release)

    def get_release(self, release_id):
        self.release_reads += 1
        release = copy.deepcopy(next(item for item in self.items if item["id"] == release_id))
        if self.asset_visibility_delay:
            self.asset_visibility_delay -= 1
            release["assets"] = []
        return release

    def upload(self, tag, archive):
        self.uploads += 1
        data = archive.read_bytes()
        self.archives[(tag, archive.name)] = data
        self.find(tag)["assets"].append({
            "name": archive.name,
            "state": "uploaded",
            "size": len(data),
            "digest": "sha256:" + hashlib.sha256(data).hexdigest(),
        })

    def delete_incomplete_asset(self, tag, name):
        self.find(tag)["assets"] = [item for item in self.find(tag)["assets"] if item["name"] != name]

    def download(self, tag, name, directory):
        destination = directory / name
        destination.write_bytes(self.archives[(tag, name)])
        return destination

    def publish(self, tag, latest):
        self.publications += 1
        self.find(tag)["draft"] = False
        if latest:
            self.latest = tag

    def find(self, tag):
        return next(item for item in self.items if item["tag_name"] == tag)


def make_archive(root, version="3.0.0", app_version=None):
    path = root / "target" / "app" / f"Endu-{version}.zip"
    path.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(path, "w") as archive:
        archive.writestr("Endu.app/Contents/Info.plist", plistlib.dumps({
            "CFBundleIdentifier": "dev.publio.hex-openrouter",
            "CFBundleShortVersionString": app_version or version,
        }))
        archive.writestr("Endu.app/Contents/MacOS/endu", b"synthetic executable")
    return path


def make_linux_archive(root, version="3.0.0", binary_bytes=b"synthetic linux elf", bad_sha=False):
    tar_path = root / "target" / "app" / f"Endu-{version}-linux-x64.tar.gz"
    tar_path.parent.mkdir(parents=True, exist_ok=True)
    with tarfile.open(tar_path, "w:gz") as bundle:
        info = tarfile.TarInfo("endu")
        info.size = len(binary_bytes)
        info.mode = 0o755
        bundle.addfile(info, io.BytesIO(binary_bytes))
    digest = "0" * 64 if bad_sha else hashlib.sha256(tar_path.read_bytes()).hexdigest()
    sha_path = Path(str(tar_path) + ".sha256")
    sha_path.write_text(f"{digest}  {tar_path.name}\n", encoding="utf-8")
    return tar_path, sha_path


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        # Tests must never invoke personal signing helpers or credential rewrites.
        self.git_environment = patch.dict(os.environ, {
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_COUNT": "0",
        })
        self.git_environment.start()
        self.addCleanup(self.git_environment.stop)
        self.temporary = tempfile.TemporaryDirectory(prefix="hex-release-test-")
        self.addCleanup(self.temporary.cleanup)
        self.directory = Path(self.temporary.name)
        self.root = self.directory / "source"
        self.remote = self.directory / "origin.git"
        run("git", "init", "--bare", "--initial-branch=main", str(self.remote))
        run("git", "init", "--initial-branch=main", str(self.root))
        self.git("config", "user.name", "Release Test")
        self.git("config", "user.email", "test@example.invalid")
        (self.root / "Cargo.toml").write_text('[package]\nname="hex"\nversion="3.0.0"\n')
        (self.root / CASK).parent.mkdir()
        (self.root / CASK).write_text('cask "hex-openrouter" do\n  version "2.1.24-4"\nend\n')
        (self.root / ".gitignore").write_text("/target\n")
        self.git("add", ".")
        self.git("commit", "-m", "source")
        self.git("remote", "add", "origin", str(self.remote))
        self.git("push", "origin", "main")
        self.source = self.git("rev-parse", "HEAD").stdout.strip()
        self.archive = make_archive(self.root)
        self.github = FakeGitHub()

    def git(self, *args):
        return run("git", *args, cwd=self.root)

    def publisher(self):
        return Publisher(self.root, "example/hex", self.github)

    def remote_file(self, path):
        return run("git", "--git-dir", str(self.remote), "show", f"main:{path}").stdout

    def advance_main(self, filename, content):
        other = self.directory / "concurrent"
        if not other.exists():
            run("git", "clone", str(self.remote), str(other))
        else:
            run("git", "pull", "--ff-only", cwd=other)
        run("git", "config", "user.name", "Release Test", cwd=other)
        run("git", "config", "user.email", "test@example.invalid", cwd=other)
        path = other / filename
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)
        run("git", "add", filename, cwd=other)
        run("git", "commit", "-m", "concurrent change", cwd=other)
        run("git", "push", "origin", "main", cwd=other)

    def test_keep_draft_then_finalize_requires_linux_assets(self):
        publisher = self.publisher()
        publisher.publish(keep_draft=True)
        release = self.github.find("v3.0.0")
        self.assertTrue(release["draft"])
        self.assertIsNone(self.github.latest)
        self.assertNotIn('version "3.0.0"', self.remote_file(CASK))

        with self.assertRaises(Exception):
            publisher.finalize()
        self.assertTrue(self.github.find("v3.0.0")["draft"])

        release = self.github.find("v3.0.0")
        for name in ("Endu-3.0.0-linux-x64.tar.gz", "Endu-3.0.0-linux-x64.tar.gz.sha256"):
            release["assets"].append(
                {"name": name, "state": "uploaded", "size": 10, "digest": None}
            )
        publisher.finalize()
        self.assertFalse(self.github.find("v3.0.0")["draft"])
        self.assertEqual(self.github.latest, "v3.0.0")
        self.assertIn('version "3.0.0"', self.remote_file(CASK))

    def test_first_release_uses_cargo_version_and_exact_source(self):
        publisher = self.publisher()
        self.assertEqual(publisher.plan(), {"version": "3.0.0", "build": "true", "skip": "false"})
        publisher.publish()
        self.assertEqual(publisher.tag_commit(), self.source)
        self.assertEqual(self.github.latest, "v3.0.0")
        self.assertEqual(self.github.uploads, 1)
        cask = self.remote_file(CASK)
        self.assertIn('version "3.0.0"', cask)
        self.assertIn('/v#{version}/Endu-#{version}.zip', cask)
        self.assertIn(archive_checksum(self.archive, "3.0.0"), cask)

    def test_first_endu_release_replaces_the_legacy_cask_and_maps_its_token(self):
        self.git("mv", str(CASK), str(LEGACY_CASK))
        self.git("commit", "-m", "legacy cask only")
        self.git("push", "origin", "main")
        self.publisher().publish()
        self.assertIn('cask "endu" do', self.remote_file(CASK))
        self.assertIn('app "Endu.app"', self.remote_file(CASK))
        self.assertEqual(
            json.loads(self.remote_file(CASK_RENAMES)),
            {"hex-openrouter": "endu"},
        )
        listing = run("git", "--git-dir", str(self.remote), "ls-tree", "-r",
                      "--name-only", "main").stdout.split()
        self.assertNotIn(str(LEGACY_CASK), listing)

    def test_published_version_skips_build_and_is_not_overwritten(self):
        self.publisher().publish()
        self.archive.unlink()
        self.advance_main("new-code.txt", "same Cargo version, not a new release")
        self.git("fetch", "origin", "main")
        self.git("checkout", "--detach", "FETCH_HEAD")
        before = self.git("rev-parse", "HEAD").stdout
        publisher = self.publisher()
        self.assertEqual(publisher.plan()["build"], "false")
        publisher.publish()
        self.assertEqual(self.github.uploads, 1)
        self.assertEqual(self.github.publications, 1)
        self.assertEqual(self.git("rev-parse", "HEAD").stdout, before)

    def test_rerun_repairs_cask_after_publication_failure(self):
        publisher = self.publisher()
        publisher.update_cask = lambda _: (_ for _ in ()).throw(RuntimeError("push rejected"))
        with self.assertRaisesRegex(RuntimeError, "push rejected"):
            publisher.publish()
        self.archive.unlink()
        self.assertIn('version "2.1.24-4"', self.remote_file(CASK))
        self.publisher().publish()
        self.assertIn('version "3.0.0"', self.remote_file(CASK))
        self.assertEqual(self.github.uploads, 1)
        self.assertEqual(self.github.publications, 1)

    def test_old_rerun_preserves_newer_cask_and_latest(self):
        self.publisher().publish()
        newer = render_cask("3.0.1", "a" * 64, "example/hex")
        self.advance_main(str(CASK), newer)
        self.github.create_draft("v3.0.1", "newer source")
        self.github.publish("v3.0.1", True)
        self.publisher().publish()
        self.assertEqual(self.remote_file(CASK), newer)
        self.assertEqual(self.github.latest, "v3.0.1")
        self.assertEqual(self.github.uploads, 1)

    def test_main_advancing_during_cask_push_keeps_new_source(self):
        publisher = self.publisher()
        original_git = publisher.git
        raced = False

        def git_with_concurrent_push(*args, **kwargs):
            nonlocal raced
            if args == ("push", "origin", "HEAD:refs/heads/main") and not raced:
                raced = True
                self.advance_main("concurrent.txt", "keep this change")
            return original_git(*args, **kwargs)

        publisher.git = git_with_concurrent_push
        publisher.publish()
        self.assertTrue(raced)
        self.assertEqual(self.remote_file("concurrent.txt"), "keep this change")
        self.assertIn('version "3.0.0"', self.remote_file(CASK))
        self.assertEqual(publisher.tag_commit(), self.source)

    def test_draft_resumes_without_replacing_uploaded_asset(self):
        publisher = self.publisher()
        publisher.ensure_source_tag()
        self.github.create_draft("v3.0.0", self.source)
        self.github.upload("v3.0.0", self.archive)
        publisher.publish()
        self.assertEqual(self.github.uploads, 1)
        self.assertEqual(self.github.publications, 1)

    def test_signed_release_rechecks_a_resumed_remote_asset_before_publication(self):
        (self.root / "Cargo.toml").write_text('[package]\nname="hex"\nversion="3.0.5"\n')
        self.git("add", "Cargo.toml")
        self.git("commit", "-m", "signing migration")
        self.git("push", "origin", "main")
        archive = make_archive(self.root, "3.0.5")
        publisher = self.publisher()
        publisher.ensure_source_tag()
        self.github.create_draft("v3.0.5", publisher.source)
        self.github.upload("v3.0.5", archive)
        with patch("release.verify_archive", side_effect=ValueError("wrong signing identity")) as verify:
            with self.assertRaisesRegex(ValueError, "wrong signing identity"):
                publisher.publish()
            verify.assert_called_once()
        self.assertEqual(self.github.publications, 0)
        self.assertTrue(self.github.find("v3.0.5")["draft"])
        self.assertIn('version "2.1.24-4"', self.remote_file(CASK))

    def test_create_response_survives_stale_listing_and_delayed_assets(self):
        self.github.stale_listing = True
        self.github.asset_visibility_delay = 2
        with patch("release.time.sleep") as sleep:
            self.publisher().publish()
        self.assertEqual(self.github.release_reads, 3)
        self.assertEqual(sleep.call_count, 2)
        self.assertEqual(self.github.uploads, 1)
        self.assertEqual(self.github.publications, 1)
        self.assertIn('version "3.0.0"', self.remote_file(CASK))

    def test_asset_visibility_timeout_preserves_draft_and_cask(self):
        self.github.asset_visibility_delay = 10
        with patch("release.time.sleep") as sleep:
            with self.assertRaisesRegex(RuntimeError, "rerun to resume the draft"):
                self.publisher().publish()
        self.assertEqual(self.github.release_reads, 5)
        self.assertEqual(sleep.call_count, 4)
        self.assertEqual(self.github.uploads, 1)
        self.assertEqual(self.github.publications, 0)
        self.assertTrue(self.github.find("v3.0.0")["draft"])
        self.assertIn('version "2.1.24-4"', self.remote_file(CASK))

    def test_tag_collision_rejects_different_source(self):
        self.publisher().ensure_source_tag()
        (self.root / "new-code.txt").write_text("different source")
        self.git("add", ".")
        self.git("commit", "-m", "same version, other source")
        with self.assertRaisesRegex(ValueError, "different source"):
            self.publisher().publish()
        self.assertEqual(self.github.uploads, 0)

    def test_uncommitted_version_cannot_label_an_older_source(self):
        (self.root / "Cargo.toml").write_text('[package]\nname="hex"\nversion="3.0.1"\n')
        make_archive(self.root, version="3.0.1")
        with self.assertRaisesRegex(ValueError, "not committed"):
            self.publisher().publish()
        self.assertEqual(self.github.uploads, 0)

    def test_wrong_bundle_version_never_publishes_or_updates_cask(self):
        make_archive(self.root, app_version="2.9.0")
        with self.assertRaisesRegex(ValueError, "App version"):
            self.publisher().publish()
        self.assertEqual(self.github.publications, 0)
        self.assertIn('version "2.1.24-4"', self.remote_file(CASK))

    def test_published_source_version_must_match_tag(self):
        (self.root / "Cargo.toml").write_text('[package]\nname="hex"\nversion="2.9.0"\n')
        self.git("add", ".")
        self.git("commit", "-m", "wrong version")
        self.git("push", "origin", "HEAD:refs/tags/v3.0.0")
        self.git("checkout", "--detach", self.source)
        self.github.create_draft("v3.0.0", "wrong source")
        self.github.upload("v3.0.0", self.archive)
        self.github.publish("v3.0.0", True)
        with self.assertRaisesRegex(ValueError, "Cargo version"):
            self.publisher().publish()
        self.assertIn('version "2.1.24-4"', self.remote_file(CASK))

    def test_stale_unpublished_version_is_not_allocated_another_number(self):
        newer = {"tag_name": "v3.0.1", "draft": False, "prerelease": False}
        self.assertEqual(release_plan("3.0.0", [newer]),
                         {"version": "3.0.0", "build": "false", "skip": "true"})

    def test_linux_publishes_first_then_macos_attaches_and_updates_cask(self):
        tar_path, sha_path = make_linux_archive(self.root)
        self.assertEqual(
            self.publisher().plan("linux"),
            {"version": "3.0.0", "build": "true", "skip": "false"},
        )
        self.publisher().publish_linux()
        self.assertEqual(self.publisher().tag_commit(), self.source)
        self.assertFalse(self.github.find("v3.0.0")["draft"])
        self.assertEqual(self.github.latest, "v3.0.0")
        self.assertEqual(self.github.uploads, 2)
        self.assertIn('version "2.1.24-4"', self.remote_file(CASK))
        self.assertEqual(
            self.publisher().plan("linux"),
            {"version": "3.0.0", "build": "false", "skip": "false"},
        )
        self.assertEqual(
            self.publisher().plan("macos"),
            {"version": "3.0.0", "build": "true", "skip": "false"},
        )

        # macOS attaches later without overwriting Linux assets or re-publishing.
        self.publisher().publish()
        self.assertEqual(self.github.uploads, 3)
        self.assertEqual(self.github.publications, 1)
        self.assertIn('version "3.0.0"', self.remote_file(CASK))
        self.assertEqual(
            self.publisher().plan("macos"),
            {"version": "3.0.0", "build": "false", "skip": "false"},
        )
        names = {asset["name"] for asset in self.github.find("v3.0.0")["assets"]}
        self.assertEqual(names, {"Endu-3.0.0.zip", tar_path.name, sha_path.name})

    def test_macos_publishes_first_then_linux_attaches_without_touching_cask(self):
        self.publisher().publish()
        cask_before = self.remote_file(CASK)
        self.assertEqual(
            self.publisher().plan("linux"),
            {"version": "3.0.0", "build": "true", "skip": "false"},
        )
        source_ref = self.publisher().source_ref()
        self.assertEqual(source_ref, "refs/tags/v3.0.0")
        self.git("fetch", "origin", source_ref)
        self.git("checkout", "--detach", "FETCH_HEAD")
        tar_path, sha_path = make_linux_archive(self.root)
        self.publisher().publish_linux()
        self.assertEqual(self.github.uploads, 3)
        self.assertEqual(self.github.publications, 1)
        self.assertEqual(self.remote_file(CASK), cask_before)
        names = {asset["name"] for asset in self.github.find("v3.0.0")["assets"]}
        self.assertEqual(names, {"Endu-3.0.0.zip", tar_path.name, sha_path.name})

    def test_linux_rerun_never_overwrites_uploaded_assets(self):
        tar_path, sha_path = make_linux_archive(self.root)
        self.publisher().publish_linux()
        tar_path.unlink()
        sha_path.unlink()
        self.publisher().publish_linux()
        self.assertEqual(self.github.uploads, 2)
        self.assertEqual(self.github.publications, 1)

    def test_linux_checksum_mismatch_never_tags_or_uploads(self):
        tar_path, sha_path = make_linux_archive(self.root, bad_sha=True)
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            linux_archive_checksum(tar_path, sha_path, "3.0.0")
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            self.publisher().publish_linux()
        self.assertIsNone(self.publisher().tag_commit())
        self.assertEqual(self.github.uploads, 0)

    def test_concurrent_release_creation_race_reuses_existing_release(self):
        make_linux_archive(self.root)
        original_create = self.github.create_draft

        def racing_create(tag, source):
            original_create(tag, source)
            raise RuntimeError("gh failed: already_exists")

        self.github.create_draft = racing_create
        self.publisher().publish_linux()
        self.assertEqual(self.github.uploads, 2)
        self.assertFalse(self.github.find("v3.0.0")["draft"])

    def test_source_ref_pins_existing_tag_after_main_advances(self):
        self.assertEqual(self.publisher().source_ref(), self.source)
        self.publisher().ensure_source_tag()
        self.advance_main("docs.txt", "follow-up commit with same Cargo version")
        self.git("fetch", "origin", "main")
        self.git("checkout", "--detach", "FETCH_HEAD")
        self.assertEqual(self.publisher().source_ref(), "refs/tags/v3.0.0")


if __name__ == "__main__":
    unittest.main()
