"""Tests for the exact discovery entry point, with no network or credentials."""
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import track


def release(source, *, draft=False, rc=None):
    return dict(tag_name=source, draft=draft, published_at="today",
                prerelease="-rc." in source if rc is None else rc)


def packaged(source, revision=0, *, legacy=False):
    prefix = "adp-ci-" if not revision else "adp-"
    row = release(f"{prefix}{source}-{revision}")
    name = "arke-drive-pool" if legacy else "drive-pool"
    row["assets"] = [dict(name=n, state="uploaded") for n in (
        "commit.txt", "RELEASE.md", "SHA256SUMS",
        f"{name}-{source[1:]}-adp.{revision}-windows-x64.zip")]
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

    def test_renamed_archives_do_not_trigger_duplicate_releases(self):
        old = packaged("v0.13.2", legacy=True)
        new = packaged("v0.15.2")
        wrong = packaged("v0.15.3")
        wrong["assets"][-1] = old["assets"][-1]
        incomplete = packaged("v0.15.2-rc.1", legacy=True)
        incomplete["assets"][1]["state"] = "starter"
        published = set(track.package_versions([old, new, wrong, incomplete]))
        self.assertEqual(published, {"v0.13.2", "v0.15.2"})
        self.assertIsNone(track.next_release(["v0.15.2", "v0.13.2"], published))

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
    def test_zero_input_dispatch_follows_the_schedule(self, api):
        rows = [release("v0.13.0-rc.3"), release("v0.12.4")]
        fork = [packaged("v0.13.0-rc.2"), packaged("v0.12.3", 3)]
        with tempfile.TemporaryDirectory() as root:
            def fire(event, catch_up, copies):
                api.side_effect = [rows, copies, {"sha": "b" * 40}]
                output = Path(root) / (event + ".txt")
                output.write_text("")
                env = dict(GITHUB_EVENT_NAME=event, CATCH_UP=catch_up,
                           GITHUB_OUTPUT=str(output), GITHUB_STEP_SUMMARY=str(Path(root) / "summary"))
                with patch.dict(os.environ, env, clear=True):
                    track.main()
                return dict(line.split("=", 1) for line in output.read_text().splitlines())

            for expected in ("v0.12.4", "v0.13.0-rc.3", None):
                task = fire("workflow_dispatch", "true", fork)
                self.assertEqual(task, fire("schedule", "", fork))
                if expected:
                    self.assertEqual(task["source"], expected)
                    self.assertEqual(task["mode"], "sync")
                    self.assertEqual(task["tag"], f"adp-ci-{expected}-0")
                    fork.append(packaged(expected))
                else:
                    self.assertEqual(task, {"active": "false"})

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
