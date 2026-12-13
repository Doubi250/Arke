"""Verify the tested ZIP and a reviewer-provided digest of private machine results."""
import hashlib
import io
import json
import os
from pathlib import Path
import re
import sys
import zipfile

REQUIRED = {"adp.exe", "adpd.exe", "arke.exe", "portable", "commit.txt",
            "Install.ps1", "Install-Service.ps1", "Remove-Service.ps1", "Open.ps1",
            "Uninstall.ps1", "Test-GoogleDrivePool.ps1", "README.md",
            "ADP-LICENSES.txt", "docs/deployment.md", "docs/recovery.md"}


def check(ok, reason):
    if not ok:
        raise ValueError(reason)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def inspect_zip(source, root, commit):
    hashes = {}
    with zipfile.ZipFile(source) as z:
        names = z.namelist()
        check(len(names) == len(set(s.casefold() for s in names)), "Duplicate Windows name")
        for item in names:
            check(item.startswith(root + "/") and re.fullmatch("[a-zA-Z0-9_./-]+", item)
                  and all(s and not s.endswith(".") for s in item.rstrip("/").split("/")),
                  "Invalid ZIP path")
        manifest = z.read(root + "/SHA256FILES").decode().splitlines()
        for line in manifest:
            digest, name = line.split("  ", 1)
            check(name not in hashes and name != "SHA256FILES", "Duplicate manifest entry")
            hashes[name] = digest
        check(REQUIRED <= hashes.keys(), "Incomplete package")
        files = {s[len(root) + 1:] for s in names if not s.endswith("/")}
        check(files == set(hashes) | {"SHA256FILES"}, "Wrong package contents")
        for name, digest in hashes.items():
            check(sha(z.read(root + "/" + name)) == digest, "Payload hash mismatch: " + name)
        check(z.read(root + "/commit.txt") == (commit + "\n").encode(), "Wrong commit")


def archive(dist, commit):
    package, = dist.glob("*.zip")
    digest = sha(package.read_bytes())
    check((dist / "SHA256SUMS").read_text().splitlines() ==
          [digest + "  " + package.name], "Wrong ZIP hash")
    check((dist / "commit.txt").read_bytes() == (commit + "\n").encode(), "Wrong revision")
    inspect_zip(package, package.stem, commit)
    return digest


def evidence(reviews, run, commit, digest):
    check(re.fullmatch(r"[0-9]+", run) and re.fullmatch("[a-f0-9]{40}", commit)
          and re.fullmatch("[a-f0-9]{64}", digest), "Invalid candidate identity")
    prefix = f"adp-evidence-v1 {run} {commit} {digest} "
    for row in reviews:
        if (row["state"] == "approved"
                and any(e["name"] == "adp-release" for e in row["environments"])):
            m = re.fullmatch(re.escape(prefix) + r"([a-f0-9]{64})", row.get("comment") or "")
            if m:
                return m[1]
    raise ValueError("Missing approval bound to this run, merged commit, ZIP and report digest")


def probe():
    commit, digest, report = "a" * 40, "b" * 64, "c" * 64
    review = {"state": "approved", "environments": [{"name": "adp-release"}],
              "comment": f"adp-evidence-v1 123 {commit} {digest} {report}"}
    check(evidence([review], "123", commit, digest) == report, "Valid approval rejected")

    def refuse(fn, *args):
        try:
            fn(*args)
        except ValueError:
            return
        raise ValueError("Accepted an invalid approval or package")

    for row in (dict(review, state="rejected"), dict(review, comment="ok"),
                dict(review, environments=[{"name": "unrelated"}])):
        refuse(evidence, [row], "123", commit, digest)
    refuse(evidence, [review], "124", commit, digest)
    refuse(evidence, [review], "123", "d" * 40, digest)
    refuse(evidence, [review], "123", commit, "d" * 64)

    def fixture(names, bad=None):
        data = io.BytesIO()
        with zipfile.ZipFile(data, "w") as z:
            lines = []
            for name in names:
                content = (commit + "\n").encode() if name == "commit.txt" else b"x"
                lines.append(sha(content) + "  " + name)
                z.writestr("bin/" + name, b"tampered" if name == bad else content)
            z.writestr("bin/SHA256FILES", "\n".join(lines))
        return data

    inspect_zip(fixture(REQUIRED), "bin", commit)
    refuse(inspect_zip, fixture(REQUIRED - {"Install-Service.ps1"}), "bin", commit)
    refuse(inspect_zip, fixture(REQUIRED, "adpd.exe"), "bin", commit)
    refuse(inspect_zip, fixture(REQUIRED | {"ARKE.EXE"}), "bin", commit)
    refuse(inspect_zip, fixture(REQUIRED | {"../escape"}), "bin", commit)
    refuse(inspect_zip, fixture(REQUIRED), "bin", "d" * 40)
    print("PASS package and review binding controls")


if __name__ == "__main__":
    match sys.argv[1:]:
        case ["probe"]:
            probe()
        case ["archive", directory]:
            print(archive(Path(directory), os.environ["SHA"]))
        case ["review"]:
            report = evidence(json.load(sys.stdin), os.environ["GITHUB_RUN_ID"],
                              os.environ["SHA"], os.environ["DIGEST"])
            print(report)
        case _:
            raise SystemExit("Usage: gate.py probe | archive DIRECTORY | review")
