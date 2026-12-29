"""Native Linux/macOS release gate. Uses only already-installed build tools."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
NAME = "ahao-system-monitor"


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def local_directory(path):
    path.mkdir(exist_ok=True)
    require(path.is_dir() and path.resolve(strict=True) == path and not path.is_symlink(),
            f"expected ordinary local directory: {path}")
    return path


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def publish(candidate, destination, expected):
    # Stage on the destination filesystem and replace by atomic rename. A live
    # Unix instance retains its old executable inode; it is never terminated.
    require(not destination.is_symlink() and (not destination.exists() or destination.is_file()),
            f"expected an ordinary release file: {destination}")
    fd, staging_name = tempfile.mkstemp(prefix=f".{NAME}-pending-", dir=destination.parent)
    os.close(fd)
    staged = Path(staging_name)
    backup = None
    installed = False
    rollback_failed = False
    try:
        shutil.copy2(candidate, staged)
        require(digest(staged) == expected, "staged release checksum mismatch")
        with staged.open("rb") as source:
            os.fsync(source.fileno())
        if destination.exists():
            # Preserve the previous file for rollback; don't overwrite it in place.
            fd, backup_name = tempfile.mkstemp(prefix=f".{NAME}-backup-", dir=destination.parent)
            os.close(fd)
            backup = Path(backup_name)
            shutil.copy2(destination, backup)
        os.replace(staged, destination)
        installed = True
        require(digest(destination) == expected, "published release checksum mismatch")
        print(f"SHA256 {expected}  {destination}", flush=True)
    except BaseException:
        if installed:
            try:
                if backup is not None:
                    os.replace(backup, destination)
                else:
                    destination.unlink()
            except OSError as error:
                rollback_failed = True
                raise RuntimeError(f"Rollback failed; preserve {staged}, {backup}, and {destination}") from error
        raise
    finally:
        if not rollback_failed:
            for item in (staged, backup):
                if item is not None:
                    try:
                        item.unlink(missing_ok=True)
                    except OSError as error:
                        print(f"warning: preserved temporary release file {item}: {error}", file=sys.stderr)


def build(args):
    import fcntl  # Unix only

    env = {**os.environ, "PYTHON": sys.executable, "PYTHONDONTWRITEBYTECODE": "1",
           "PYTHONOPTIMIZE": "0", "CARGO_BUILD_JOBS": str(args.jobs)}
    cargo, node, tsc = (shutil.which(name) for name in ("cargo", "node", "tsc"))
    require(cargo and node and tsc, "Cargo, Node and TypeScript (tsc) must be on PATH")
    require(sys.version_info >= (3, 11), "Python 3.11+ required")

    def command(*argv, capture=False, check=True):
        return subprocess.run(argv, cwd=ROOT, env=env, check=check,
                              stdout=subprocess.PIPE if capture else None,
                              text=True, encoding="utf-8")

    cache = local_directory(ROOT / ".build-cache")
    target = local_directory(ROOT / "target")
    env["CARGO_TARGET_DIR"] = str(target)
    manifest = ROOT / "Cargo.toml"
    lock_flags = ["--locked", "--manifest-path", str(manifest)]
    if args.offline:
        lock_flags.append("--offline")

    release_lock = cache / "release.lock"
    # Do not follow a filesystem link planted at the lock path.
    with os.fdopen(os.open(release_lock, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600), "rb+") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        with tempfile.TemporaryDirectory(prefix="release-", dir=cache) as td:
            stage = Path(td)
            metadata = json.loads(command(cargo, "metadata", "--format-version=1", "--no-deps",
                                          *lock_flags, capture=True).stdout)
            packages = [p for p in metadata["packages"] if p["name"] == NAME and
                        Path(p["manifest_path"]).resolve() == manifest]
            require(len(packages) == 1, "cannot identify the root Cargo package")
            pkg = packages[0]
            view_version = json.loads((ROOT / "sdk/view/package.json").read_text(encoding="utf-8"))["version"]
            require(pkg["version"] == view_version, "collector and presentation SDK versions disagree")

            command(cargo, "test", "--target-dir", str(target), *lock_flags)
            result = command(cargo, "build", "--release", "--bin", NAME, "--target-dir", str(target),
                             "--message-format=json-render-diagnostics", *lock_flags, capture=True, check=False)
            artifacts = set()
            for line in result.stdout.splitlines():
                if not line.lstrip().startswith("{"):
                    print(line)
                    continue
                message = json.loads(line)
                if message["reason"] == "compiler-message":
                    rendered = message.get("message", {}).get("rendered")
                    if rendered:
                        print(rendered, file=sys.stderr)
                if (message["reason"] == "compiler-artifact" and message["package_id"] == pkg["id"] and
                    message["target"]["name"] == NAME and "bin" in message["target"]["kind"] and
                    message.get("executable")):
                    artifacts.add(Path(message["executable"]))
            result.check_returncode()
            require(len(artifacts) == 1, "Cargo did not identify exactly one executable")
            artifact = artifacts.pop()
            require(artifact.name == NAME and artifact.is_file() and not artifact.is_symlink() and
                    artifact.resolve(strict=True).is_relative_to(target) and os.access(artifact, os.X_OK),
                    "unexpected compiler artifact")
            candidate = stage / NAME
            shutil.copy2(artifact, candidate)
            expected = digest(candidate)

            command(sys.executable, "-B", "-m", "unittest", "discover", "-s", "sdk/tests", "-p", "test_client.py", "-v")
            command(node, "--test", "sdk/tests/client.test.mjs")
            view_output = stage / "view"
            command(tsc, "-p", "sdk/view/tsconfig.json", "--outDir", str(view_output), "--newLine", "lf")
            for filename in ("index.mjs", "index.d.mts"):
                require(digest(view_output / filename) == digest(ROOT / "sdk/view/lib" / filename),
                        f"Generated SDK drift: sdk/view/lib/{filename} (rebuild and review)")
            command(node, "--test", "sdk/view/index.test.mjs")
            command(sys.executable, "-B", "sdk/tests/live_examples.py", str(candidate))
            command(node, "sdk/view/live-example.mjs", str(candidate))
            metrics = command(sys.executable, "-B", "scripts/smoke_metrics.py", str(candidate), capture=True).stdout
            print(metrics, flush=True)
            require(json.loads(metrics)["version"] == pkg["version"],
                    "candidate version reported by hello disagrees with Cargo")
            if args.soak:
                command(sys.executable, "-B", "scripts/soak_metrics.py", str(candidate), "--duration",
                        str(args.soak_seconds), "--interval", str(args.soak_interval_seconds))
            require(digest(candidate) == expected, "tested candidate changed")
            # First write in dist occurs only after all gates pass.
            destination = local_directory(ROOT / "dist") / NAME
            publish(candidate, destination, expected)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--offline", action="store_true")
    parser.add_argument("--jobs", type=int, choices=range(1, 17), default=2)
    parser.add_argument("--soak", action="store_true")
    parser.add_argument("--soak-seconds", type=float, default=600)
    parser.add_argument("--soak-interval-seconds", type=float, default=2)
    args = parser.parse_args()
    if sys.platform not in ("linux", "darwin"):
        parser.error("This native gate is for Linux/macOS; use scripts/build-windows.ps1 on Windows")
    try:
        build(args)
    except (OSError, RuntimeError, subprocess.CalledProcessError, ValueError) as error:
        print(f"release gate stopped: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
