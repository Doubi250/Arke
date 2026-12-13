"""Tests for the exact discovery entry point, with no network or credentials."""
import unittest
from unittest.mock import patch

import track


def release(source, *, draft=False, rc=None):
    return dict(tag_name=source, draft=draft, published_at="today",
                prerelease="-rc." in source if rc is None else rc)


def packaged(source, revision=0):
    prefix = "adp-ci-" if not revision else "adp-"
    row = release(f"{prefix}{source}-{revision}")
    row["assets"] = [dict(name=n, state="uploaded") for n in (
        "commit.txt", "RELEASE.md", "SHA256SUMS",
        f"arke-drive-pool-{source[1:]}-adp.{revision}-windows-x64.zip")]
    return row


class Discovery(unittest.TestCase):
    def test_version_order_and_release_boundary(self):
        rows = [release("v0.13.0-rc.10"), release("v0.13.0-rc.2"), release("v0.12.3"),
                release("v0.14.0", draft=True), release("nightly"), release("v0.15.0", rc=True)]
        self.assertEqual(track.releases(rows), ["v0.13.0-rc.10", "v0.13.0-rc.2", "v0.12.3"])
        self.assertEqual(track.releases(rows + [release("v0.13.0")])[0], "v0.13.0")

    def test_complete_assets_only(self):
        missing = packaged("v0.14.0")
        missing["assets"][-1]["state"] = "starter"
        self.assertEqual(list(track.package_versions([
            packaged("v0.12.3", 3), packaged("v0.13.0-rc.2"), missing])),
            ["v0.12.3", "v0.13.0-rc.2"])

    def test_no_duplicate_and_no_rollback(self):
        recent = ["v0.13.0-rc.3", "v0.12.4"]
        self.assertEqual(track.next_release(recent, {"v0.13.0-rc.2", "v0.12.3"}), "v0.12.4")
        self.assertEqual(track.next_release(recent, {"v0.12.4"}), recent[0])
        self.assertIsNone(track.next_release(recent, set(recent)))
        self.assertIsNone(track.next_release(recent, {"v0.13.0"}))

    @patch("track.api")
    def test_exact_target_and_schedule(self, api):
        upstream = [release("v0.12.3"), release("v0.13.0-rc.2")]
        published = [packaged("v0.12.3", 3)]
        sha = "a" * 40
        api.side_effect = [upstream, published, {"sha": sha}]
        self.assertEqual(track.resolve("latest", "sync", "", "", True), dict(
            mode="sync", tag="adp-ci-v0.13.0-rc.2-0", source="v0.13.0-rc.2",
            expected=sha, target="adp/preview/0.13.0"))
        api.side_effect = [upstream, published + [packaged("v0.13.0-rc.2")]]
        self.assertIsNone(track.resolve("latest", "sync", "", "", True))
        api.side_effect = [upstream, {"sha": sha}]
        self.assertEqual(track.resolve("stable", "verify", "", "", False)["target"], "adp/stable")
        api.side_effect = [upstream, {"sha": sha}]
        with self.assertRaises(ValueError):
            track.resolve("latest", "verify", "", "b" * 40, False)

    @patch("track.api")
    def test_refuse_unpublished_or_mixed_modes(self, api):
        api.return_value = [release("v0.13.0-rc.2")]
        for source, mode, tag in [
            ("v0.13.0-rc.3", "verify", ""), ("adp/integration", "sync", ""),
            ("latest", "sync", "adp-v0.13.0-1"), ("../main", "merge", "")]:
            with self.assertRaises(ValueError):
                track.resolve(source, mode, tag, "", False)


if __name__ == "__main__":
    unittest.main()
