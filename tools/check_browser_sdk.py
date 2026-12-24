#!/usr/bin/env python3
"""Read-only SDK preflight. Never launches a browser or changes a consumer's pin."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tomllib

PIN = Path(__file__).resolve().parents[1] / "docs/sdk/host-v1.json"
UPSTREAM = "https://github.com/Herbertofury/Noxviola.git"
VERSION = "1.0.0"
# Git's repository-local environment must not redirect an explicitly
# selected SDK checkout to a different index, object store or work tree.
# Preserve global/system settings and terminal policy for normal Git use.
LOCAL_GIT_ENV = {
    "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_CONFIG", "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT", "GIT_OBJECT_DIRECTORY", "GIT_DIR", "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE", "GIT_GRAFT_FILE", "GIT_INDEX_FILE", "GIT_NAMESPACE",
    "GIT_REPLACE_REF_BASE", "GIT_PREFIX", "GIT_SHALLOW_FILE", "GIT_COMMON_DIR",
}


def git(*args, local_checkout=False):
    env = {**os.environ, "GIT_TERMINAL_PROMPT": "0"}
    command = ["git", "--no-optional-locks"]
    if local_checkout:
        env = {k: v for k, v in env.items()
               if k not in LOCAL_GIT_ENV and not re.fullmatch(r"GIT_CONFIG_(KEY|VALUE)_\d+", k)}
        env["GIT_NO_REPLACE_OBJECTS"] = "1"
        # The minimum local Git version is checked before these options.
        # Do not let a configured monitor execute or hide working-tree edits.
        command += ["-c", "core.fsmonitor=false", "-c", "core.untrackedCache=false"]
    result = subprocess.run([*command, *args], stdin=subprocess.DEVNULL,
                            capture_output=True, check=True, timeout=30, env=env)
    return result.stdout.decode("utf-8").strip()


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate SDK contract field")
        result[key] = value
    return result


def read_pin():
    pin = json.loads(PIN.read_text(encoding="utf-8"), object_pairs_hook=unique_object)
    contracts = pin["verified_contracts"]
    if (pin["schema"] != "noxviola.process-host.v1" or pin["owner"] != "Herbertofury/Noxviola"
            or pin["runtime_qualified"] is not False or type(pin["protocol"]) is not int or pin["protocol"] != 1
            or pin["crate"] != "noxviola-core" or pin["license"] != "GPL-3.0-only"
            or not all(re.fullmatch(r"[a-f0-9]{40}", pin[k]) for k in ("source_revision", "core_tree"))
            or not re.fullmatch(r"refs/heads/[a-zA-Z0-9/_-]+", pin["source_ref"])
            or not isinstance(contracts, list) or len(contracts) != 3
            or set(contracts) != {"request-roundtrip", "profile-namespace", "input-budget"}):
        raise ValueError("unsupported SDK contract")
    return pin


def require_safe_local_git():
    # Git <=2.35.1 treated even "false" as a monitor hook pathname.
    # https://git-scm.com/docs/git-config#Documentation/git-config.txt-corefsmonitor
    version = git("--version")
    parsed = re.fullmatch(r"git version (\d+)\.(\d+)\.(\d+)([.\s-].*)?", version)
    if not parsed:
        raise ValueError("Local SDK source checks require Git 2.35.2 or newer")
    number = tuple(int(parsed.group(i)) for i in range(1, 4))
    if (number < (2, 35, 2)
            or (number == (2, 35, 2) and re.search(r"[.-]rc\d", parsed.group(4) or "", re.I))):
        raise ValueError("Local SDK source checks require Git 2.35.2 or newer")


def check_source(source, pin):
    require_safe_local_git()

    def local(*args):
        return git("-C", str(source), *args, local_checkout=True)
    # Git accepts a subdirectory of a checkout, but the filesystem package
    # paths below are relative to --source. Bind both to the same root
    # before accepting any status or object-tree observation.
    if Path(local("rev-parse", "--show-toplevel")).resolve() != source.resolve():
        raise ValueError("SDK source must be the exact Git checkout root")
    if local("rev-parse", "--verify", "HEAD") != pin["source_revision"]:
        raise ValueError("wrong shared-host revision; the index or standalone browser is not this SDK")
    if local("rev-parse", "--verify", "HEAD:native/core") != pin["core_tree"]:
        raise ValueError("unexpected core tree")
    # Git status deliberately hides assume-unchanged and skip-worktree paths.
    # A status-only clean receipt cannot qualify those tracked SDK bytes.
    entries = [entry for entry in local("ls-files", "-v", "-z", "--", "native/core").split("\0") if entry]
    if any(entry[:1] == "S" or entry[:1].islower() for entry in entries):
        raise ValueError("SDK working tree has hidden index flags; review tracked source before qualification")
    if not entries or any(entry[1:2] != " " for entry in entries):
        raise ValueError("SDK tracked core inventory is unavailable")
    paths = [entry[2:] for entry in entries]
    # Git status can execute a configured clean/process filter when
    # checking a tracked file. Attribute inspection itself does not run
    # filters; refuse active attributes before allowing status to read.
    fields = local("check-attr", "-z", "filter", "--", *paths).split("\0")
    if fields[-1:] == [""]:
        fields.pop()
    if (len(fields) != len(paths) * 3
            or any(fields[i:i+2] != [path, "filter"]
                   for i, path in zip(range(0, len(fields), 3), paths))):
        raise ValueError("SDK source filter attributes could not be verified")
    if any(value not in ("unspecified", "unset") for value in fields[2::3]):
        raise ValueError("SDK source has active Git filter attributes; review without executing filters")
    if local("status", "--porcelain", "--untracked-files=normal", "--", "native/core"):
        raise ValueError("SDK working tree contains local changes")
    core = source / "native/core"
    if not (core / "src/host.rs").is_file() or not (core / "Cargo.lock").is_file():
        raise ValueError("materialize native/core from the exact pin before qualification")
    package = read_toml(core / "Cargo.toml")["package"]
    if (package["name"], package["version"], package["license"]) != (
            pin["crate"], pin["crate_version"], pin["license"]):
        raise ValueError("source package or license mismatch")


def read_toml(path):
    if not path.is_file() or path.is_symlink() or path.stat().st_size > 8 * 1024**2:
        raise ValueError("expected regular manifest or lockfile of at most 8 MiB")
    with path.open("rb") as stream:
        return tomllib.load(stream)


def check_consumer(manifest, lock, pin):
    dep = read_toml(manifest).get("dependencies", {}).get(pin["crate"])
    revision = pin["source_revision"]
    if (not isinstance(dep, dict) or dep.get("git") != UPSTREAM or dep.get("rev") != revision
            or dep.get("package", pin["crate"]) != pin["crate"]
            or any(k in dep for k in ("branch", "tag", "path"))):
        raise ValueError("expected an exact direct Noxviola dependency, not a tag or a branch")
    rows = [p for p in read_toml(lock)["package"] if p["name"] == pin["crate"]]
    if (len(rows) != 1 or rows[0].get("source") != f"git+{UPSTREAM}?rev={revision}#{revision}"
            or rows[0]["version"] != pin["crate_version"]):
        raise ValueError("lockfile does not resolve one matching SDK package")


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--version", action="version", version=VERSION)
    p.add_argument("--source", type=Path, help="SDK checkout containing native/core, not the public index")
    p.add_argument("--manifest", type=Path, help="consumer's Cargo.toml with a direct noxviola-core dependency")
    p.add_argument("--lock", type=Path, help="consumer's workspace Cargo.lock")
    p.add_argument("--check-upstream", action="store_true", help="read the official GitHub branch tip once")
    p.add_argument("--require", action="append", default=[], metavar="CONTRACT",
                   help="require a verified SDK contract; repeat for all required capabilities")
    p.add_argument("--json", action="store_true")
    args = p.parse_args(argv)
    try:
        pin = read_pin()
        if bool(args.manifest) != bool(args.lock):
            raise ValueError("--manifest and --lock must be supplied together")
        if args.source:
            check_source(args.source, pin)
        if args.manifest:
            check_consumer(args.manifest, args.lock, pin)
        if args.check_upstream:
            ref = pin["source_ref"]
            result = git("ls-remote", "--exit-code", UPSTREAM, ref).split()
            if result != [pin["source_revision"], ref]:
                raise ValueError("upstream moved; review the delta and retest before advancing the pin")
        if args.require and not args.source:
            raise ValueError("--require needs an exact --source checkout")
        if not set(args.require) <= set(pin["verified_contracts"]):
            raise ValueError("unsupported capability; preserve the compatible backend")
    except (OSError, subprocess.SubprocessError, KeyError, TypeError, ValueError) as exc:
        safe = str(exc) if type(exc) is ValueError else "SDK source, configuration or upstream read unavailable"
        print(json.dumps({"error":safe}) if args.json else safe, file=sys.stderr)
        return 2
    summary = {**pin, "source_checked": bool(args.source), "consumer_checked": bool(args.manifest),
               "upstream_checked": args.check_upstream, "browser_launched": False}
    if args.json:
        print(json.dumps(summary, separators=(",", ":")))
    else:
        print(f"{pin['schema']} at {pin['source_revision']}. Contract only; no browser runtime qualification.")
        print("Checked:", ", ".join(k[:-8] for k in summary if k.endswith("_checked") and summary[k]) or "pin only")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
