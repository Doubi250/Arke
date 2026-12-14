"""Summarize paired performance data for the verified Windows package.

No cloud identities, credentials, file names or arbitrary log strings are copied.
Keep the original files next to the local evidence; the summary hashes them.
"""
import argparse
import hashlib
import json
import math
from pathlib import Path
import re
from statistics import median
import zipfile


def require(ok, message):
    if not ok:
        raise ValueError(message)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def package(path):
    digest = sha(path.read_bytes())
    require(path.with_name("SHA256SUMS").read_text().splitlines() ==
            [f"{digest}  {path.name}"], "Check the downloaded archive")
    with zipfile.ZipFile(path) as z:
        def entry(name):
            return z.read(path.stem + "/" + name)
        commit = entry("commit.txt").decode().strip()
        require(re.fullmatch("[a-f0-9]{40}", commit) and
                path.with_name("commit.txt").read_text().strip() == commit,
                "Archive and build commits do not match")
        return {"zip": digest, "commit": commit, "binary": sha(entry("adp.exe")),
                "daemon": sha(entry("adpd.exe")), "desktop": sha(entry("arke.exe"))}


def check_build(sample, build):
    for key in ("binary", "daemon"):
        require(sample[key].lower() == build[key], f"Different {key} package")


def stats(ratios):
    require(len(ratios) >= 5 and all(math.isfinite(r) and r > 0 for r in ratios),
            "At least five measured pairs are required")
    values = [round(r, 3) for r in ratios]
    return {"percent": values, "min": min(values), "max": max(values),
            "median": round(median(ratios), 3), "pass": median(ratios) >= 95}


def local(data, build, read):
    check_build(data, build)
    require(not data["online"] and data["pinned"] == read and data["hot_only"] == read,
            "Use -HotOnly for T1 and default local writes for T2")
    rows = data["samples"]
    require(rows[0]["warmup"] and [x["trial"] for x in rows] == list(range(len(rows)))
            and not any(x["warmup"] for x in rows[1:]), "Expected one local warmup")
    require(len({x["mib"] for x in rows}) == 1 and
            all(re.fullmatch("[0-9a-fA-F]{64}", r["sha256"]) for r in rows),
            "Mismatched sizes or invalid hashes")
    require(all(not x["timings"]["download"]["calls"] for x in rows[1:]),
            "Local measurement included a download")
    side = "R" if read else "W"
    ratios = [100 * r["pool" + side] / r["disk" + side] for r in rows[1:]]
    return {"MiB": rows[0]["mib"], **stats(ratios)}


def cloud(rows, build):
    require(len(rows) >= 5 and len({r["MiB"] for r in rows}) == 1,
            "Expected at least five pairs of the same size")
    first = rows[0]["round"]
    for index, row in enumerate(rows):
        check_build(row, build)
        require(row["simulated"] is False and row["round"] == first + index,
                "Only consecutive real provider pairs are eligible")
        require(re.fullmatch("[0-9a-fA-F]{64}", row["sha256"])
                and row["download"]["download_bytes"] >= row["MiB"] * 1048576
                and row["download"]["requests"] > 0 and row["upload"]["remote_s"] > 0,
                "Cold network traffic and hash evidence required")
    out = {}
    for metric, name, direct in [("T3", "download", "direct_down_s"), ("T4", "upload", "direct_up_s")]:
        ratios = [100 * row[direct] / row[name]["seconds"] for row in rows]
        out[metric] = {"MiB": rows[0]["MiB"], **stats(ratios)}
    return out


def writes(groups, build):
    runs = [local(data, build, False) for data in groups]
    if len(runs) == 1:
        return runs[0]
    require(len({r["MiB"] for r in runs}) == 1, "Write sizes differ")
    require(len({(g["drive_type"], g["file_options"]) for g in groups}) == 1,
            "Do not mix write modes")
    # Warm up once per invocation. Keep every measured pair, not a median of medians.
    ratios = [100 * r["poolW"] / r["diskW"] for g in groups for r in g["samples"][1:]]
    return {"MiB": runs[0]["MiB"], **stats(ratios), "batches": runs}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--package", type=Path, required=True)
    parser.add_argument("--hot", type=Path, required=True)
    for opt in ("write", "cloud"):
        parser.add_argument("--" + opt, type=Path, action="append", required=True,
                            help="repeat in collection order for additional measurements")
    args = parser.parse_args()
    build = package(args.package)
    sources = {}

    def measurement(label, path, index=1):
        data = path.read_bytes()
        digest = sha(data)
        require(digest not in sources.values(), "Duplicate measurement file")
        sources[label if index == 1 else f"{label}_{index}"] = digest
        return json.loads(data.decode("utf-8-sig"))

    hot = measurement("hot", args.hot)
    batches = [measurement("write", path, i) for i, path in enumerate(args.write, 1)]
    rounds = [row for i, path in enumerate(args.cloud, 1) for row in measurement("cloud", path, i)]
    results = {"T1": local(hot, build, True), "T2": writes(batches, build), **cloud(rounds, build)}
    passed = all(m["pass"] for m in results.values())
    print(json.dumps({"build": build, "measurements": results, "performance_pass": passed,
                      "sources": sources}, indent=2, allow_nan=False))
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
