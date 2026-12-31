"""Plan an upstream release using only the fork's trusted workflow checkout."""
import json
import os
import re
import subprocess

FORK = "Doubi250/Arke"
UPSTREAM = "Koimsurai/Arke"
VERSION = re.compile(r"v(\d+)\.(\d+)\.(\d+)(?:-rc\.([1-9]\d*))?")
SHA = re.compile(r"[0-9a-f]{40}")


def api(path):
    return json.loads(subprocess.check_output(["gh", "api", "repos/" + path]))


def version(tag):
    match = VERSION.fullmatch(tag)
    if not match:
        raise ValueError(f"Unsupported upstream tag {tag!r}")
    major, minor, patch, rc = match.groups()
    return int(major), int(minor), int(patch), rc is None, int(rc or 0)


def releases(rows):
    """Exclude unpublished tags, nightlies, and inconsistent release metadata."""
    return sorted({
        r["tag_name"] for r in rows
        if r["published_at"] and not r["draft"] and VERSION.fullmatch(r["tag_name"])
        and r["prerelease"] == ("-rc." in r["tag_name"])
    }, key=version, reverse=True)


def package_versions(rows):
    for row in rows:
        match = re.fullmatch(r"adp-(ci-)?(v\d+\.\d+\.\d+(?:-rc\.[1-9]\d*)?)-(\d+)", row["tag_name"])
        if match and not row["draft"] and row["published_at"]:
            channel, source, revision = match.groups()
            if bool(channel) == (revision == "0"):
                names = {a["name"] for a in row["assets"] if a["state"] == "uploaded"}
                archive = f"drive-pool-{source[1:]}-adp.{revision}-windows-x64.zip"
                # Published tags keep their original asset names.
                if {"commit.txt", "RELEASE.md", "SHA256SUMS"} <= names and (
                        archive in names or "arke-" + archive in names):
                    yield source


def next_release(upstream, published):
    # A patch for an earlier stable series can arrive while a newer RC is out.
    stable = next((t for t in upstream if "-rc." not in t), None)
    last_stable = max((version(t) for t in published if "-rc." not in t), default=())
    if stable and version(stable) > last_stable:
        return stable
    if upstream and version(upstream[0]) > max(map(version, published), default=()):
        return upstream[0]
    return None


def resolve(source, mode, requested, expected, scheduled):
    if mode not in {"sync", "verify", "merge", "release"}:
        raise ValueError("Unknown promotion mode")
    if requested and mode != "release":
        raise ValueError("Only a reviewed release accepts a custom tag")
    if source == "adp/integration":
        if mode == "sync":
            raise ValueError("Automatic packages require a published upstream version")
        commit = api(f"{FORK}/commits/adp/integration")["sha"]
    else:
        upstream = releases(api(f"{UPSTREAM}/releases?per_page=100"))
        if not upstream:
            raise ValueError("No published upstream releases")
        published = set(package_versions(api(f"{FORK}/releases?per_page=100"))) if mode == "sync" else set()
        if scheduled:
            source = next_release(upstream, published)
            if not source:
                return None
        elif source == "latest":
            source = upstream[0]
        elif source == "stable":
            source = next(t for t in upstream if "-rc." not in t)
        if source not in upstream:
            raise ValueError("Select a published stable or RC release from Koimsurai/Arke")
        commit = api(f"{UPSTREAM}/commits/{source}")["sha"]
    if not SHA.fullmatch(commit) or (expected and expected != commit):
        raise ValueError("Source moved or invalid expected commit")
    target = "adp/stable"
    if "-rc." in source:
        target = "adp/preview/" + source[1:].split("-")[0]
    if mode == "sync":
        if source in published:
            return None
        if any(version(t) > version(source) and ("-rc." in t) == ("-rc." in source) for t in published):
            raise ValueError("Refusing an older upstream version for this channel")
        requested = f"adp-ci-{source}-0"
    if mode == "release" and not re.fullmatch(r"adp-v\d+\.\d+\.\d+(?:-rc\.[1-9]\d*)?-[1-9]\d*", requested):
        raise ValueError("Reviewed releases need a positive ADP revision")
    return dict(source=source, expected=commit, mode=mode, tag=requested, target=target)


def main():
    auto = os.environ["GITHUB_EVENT_NAME"] == "schedule" or os.environ.get("CATCH_UP") == "true"
    planned = resolve("latest" if auto else os.environ["SOURCE"],
                      "sync" if auto else os.environ["MODE"],
                      os.environ.get("TAG", ""), os.environ.get("EXPECTED", ""), auto)
    with open(os.environ["GITHUB_OUTPUT"], "a") as out:
        print("active=" + ("true" if planned else "false"), file=out)
        for k, v in (planned or {}).items():
            print(f"{k}={v}", file=out)
    summary = ("No unpublished stable or RC package." if not planned else
               f"{planned['mode']} {planned['source']} at {planned['expected']} → {planned['target']}")
    print(summary)
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as out:
        print(summary, file=out)
        if not planned:
            print("\n当前版本已处理，无需重复构建。[查看已有发布包](https://github.com/Doubi250/Arke/releases)", file=out)


if __name__ == "__main__":
    main()
