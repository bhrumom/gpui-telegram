#!/usr/bin/python3
"""Host-side GPUI release. All paths containing service state stay on this VM."""
import contextlib
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import sqlite3
import stat
import subprocess
import sys
import tempfile
import time
import urllib.request

STATE = Path("/var/lib/gpui-backend-deploy")
CONF = Path("/etc/gpui-backend-deploy")
DATA = Path("/opt/fabushi/data")
BIN = Path("/opt/fabushi/gpui-server/target/release")
UNITS = ("gpui-telegram-server.service", "fabushi-miniapp-server.service")
BINS = ("gpui_telegram_server", "fabushi_miniapp_server", "publish_fabushi_miniapp")
CANDIDATE = (*BINS, "gpui-db-rehearsal.sh")
PK_FILES = {"gpui_telegram.db", "fabushi_miniapp.db"}
PUBLIC = "https://connect.ombhrum.com"
VERSION = r"[0-9]+\.[0-9]+\.[0-9]+"

def require(ok):
    if not ok:
        raise RuntimeError("release invariant failed")

def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as src:
        for chunk in iter(lambda: src.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()

def directory_sync(path):
    fd = os.open(path, os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)

def journal(path, value):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as f:
        f.write(json.dumps(value, sort_keys=True).encode())
        f.flush()
        os.fsync(f.fileno())
    os.replace(f.name, path)
    directory_sync(path.parent)

def checked_config(path):
    for parent in (path, *path.parents):
        mode = parent.lstat()
        require(mode.st_uid == 0 and not (mode.st_mode & 0o022) and not parent.is_symlink())
    return path

def quiet(*argv):
    return subprocess.run(argv, check=True, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL, timeout=220).stdout.decode().strip()

def control(op):
    # Root-owned service-owner integration, scoped to GPUI only. "check"
    # proves exclusive writer membership and a functioning admission controller.
    # "close" drains ingress and durably inhibits all writer starts across reboot.
    # "sealed" verifies both barriers independently; a missing proof is an error.
    # "enable-writers" keeps ingress closed. "ingress-closed" verifies that
    # barrier; "open" admits production traffic only after local health gates.
    quiet(str(checked_config(CONF / "fence")), op)

def unit_value(unit, key):
    return quiet("systemctl", "show", "--value", "-p", key, unit)

def live_binaries():
    identities = []
    for unit, name in zip(UNITS, BINS):
        require(unit_value(unit, "ActiveState") == "active")
        pid = int(unit_value(unit, "MainPID"))
        require(pid > 1)
        live = Path("/proc") / str(pid) / "exe"
        require(live.samefile(BIN / name))
        identities.append((pid, unit_value(unit, "InvocationID"), unit_value(unit, "ActiveEnterTimestampMonotonic")))
    return identities

def metadata(url):
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(url, timeout=4) as r:
        require(r.status == 200 and r.geturl() == url)
        return json.loads(r.read(65536))

def miniapp_healthy():
    config = json.loads(checked_config(CONF / "ownership.json").read_text())
    port = config["miniapp_health_port"]
    require(type(port) is int and 0 < port <= 65535 and port != 8080)
    url = f"http://127.0.0.1:{port}/health"
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(url, timeout=4) as r:
        require(r.status == 200 and r.geturl() == url)

def healthy(version, public=False):
    base = PUBLIC if public else "http://127.0.0.1:8080"
    for _ in range(20):
        try:
            status = metadata(base + "/api/v1/status")
            cimd = metadata(base + "/oauth/mcp-client.json")
            require(status.get("status") == "healthy" and status.get("version") == version)
            require(cimd.get("client_name") == "Fabushi" and cimd.get("client_id") == PUBLIC + "/oauth/mcp-client.json")
            if not public:
                require(unit_value(UNITS[1], "ActiveState") == "active")
                miniapp_healthy()
            return
        except (RuntimeError, ValueError, OSError):
            time.sleep(1)
    raise RuntimeError("health gate failed")

def inventory():
    config = json.loads(checked_config(CONF / "ownership.json").read_text())
    require(set(config) == {"writer_units", "owned", "foreign", "miniapp_health_port"} and config["writer_units"] == list(UNITS))
    owned, foreign = config["owned"], config["foreign"]
    names = owned + foreign
    require(len(set(names)) == len(names) and PK_FILES <= set(owned))
    for n in names:
        require(isinstance(n, str) and re.fullmatch(r"[\w./-]+\.(?:db|sqlite|sqlite3)", n))
        require(not Path(n).is_absolute() and str(Path(n)) == n and ".." not in Path(n).parts)
    # Enumerate names only. Foreign database contents are never opened.
    observed = set()
    def onerror(err):
        raise err
    for root, dirs, files in os.walk(DATA, onerror=onerror):
        for d in dirs:
            require(not (Path(root) / d).is_symlink())
        for n in files:
            if n.endswith((".db", ".sqlite", ".sqlite3")):
                observed.add(str((Path(root) / n).relative_to(DATA)))
    require(observed == set(names))
    for n in owned:
        path = DATA / n
        require(path.resolve(strict=True) == path and path.is_file() and path.stat().st_nlink == 1)
    return sorted(owned)

@contextlib.contextmanager
def write_locks(data, names):
    # Hold a reserved SQLite write lock on every owned DB simultaneously.
    # SQLite also excludes in-flight writers in WAL mode.
    with contextlib.ExitStack() as stack:
        for n in names:
            db = stack.enter_context(contextlib.closing(sqlite3.connect((data / n).as_uri() + "?mode=rw", uri=True, timeout=0)))
            db.execute("BEGIN IMMEDIATE")
        yield

def snapshot(data, backup, names):
    for n in names:
        dest = backup / "sqlite" / n
        dest.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        require(not dest.exists())
        with contextlib.closing(sqlite3.connect((data / n).as_uri() + "?mode=ro", uri=True)) as src:
            with contextlib.closing(sqlite3.connect(dest)) as copy:
                src.backup(copy)
                require(copy.execute("PRAGMA integrity_check").fetchall() == [("ok",)])
        with dest.open("rb") as f:
            os.fsync(f.fileno())
        directory_sync(dest.parent)

def copy_binary(src, dst):
    require(src.is_file() and not src.is_symlink() and src.stat().st_size > 0)
    with tempfile.NamedTemporaryFile(dir=dst.parent, delete=False) as tmp:
        with src.open("rb") as f:
            shutil.copyfileobj(f, tmp)
        os.fchmod(tmp.fileno(), 0o755)
        tmp.flush()
        os.fsync(tmp.fileno())
    os.replace(tmp.name, dst)
    directory_sync(dst.parent)

def hashes(directory, names):
    return {name: digest(directory / name) for name in names}

def installed(directory):
    result = hashes(directory, BINS[:2])
    publisher = directory / BINS[2]
    require(not publisher.is_symlink())
    result[BINS[2]] = digest(publisher) if publisher.exists() else None
    return result

def rehearsal(backup, stage, old, version):
    quiet("/bin/bash", str(stage / "gpui-db-rehearsal.sh"), str(backup), str(stage), old, version)

def evidence(stage, old, version, sha):
    return {"commit": sha, "old_version": old, "version": version, "active": hashes(BIN, BINS[:2]),
            "candidate": hashes(stage, CANDIDATE)}

def exclusive_files(names, allowed_pids):
    # Reject unexpected holders, including processes from another service.
    # Snapshotting and reinstalling binaries never operates on the foreign list.
    files = set()
    for name in names:
        for suffix in ("", "-wal", "-shm", "-journal"):
            try:
                st = (DATA / (name + suffix)).stat()
            except FileNotFoundError:
                continue
            files.add((st.st_dev, st.st_ino))
    for proc in Path("/proc").iterdir():
        if not proc.name.isdigit() or int(proc.name) in allowed_pids:
            continue
        try:
            for fd in (proc / "fd").iterdir():
                try:
                    st = fd.stat()
                except FileNotFoundError:
                    continue
                require((st.st_dev, st.st_ino) not in files)
        except (FileNotFoundError, ProcessLookupError):
            continue

def stopped():
    control("sealed")
    for unit in UNITS:
        require(unit_value(unit, "ActiveState") == "inactive" and unit_value(unit, "MainPID") == "0")

def start(version):
    control("enable-writers")
    quiet("systemctl", "start", *UNITS)
    control("ingress-closed")
    healthy(version)
    # Only the read-only health and CIMD routes may pass the closed ingress.
    healthy(version, public=True)
    control("open")
    try:
        healthy(version, public=True)
    except Exception:
        control("close-ingress")
        raise

def cutover(host, record):
    # Mark the irreversible boundary durably before releasing any write protection.
    record("closing")
    host.close()
    rolled_back = False
    with host.locks():
        record("protected")
        replacing = False
        try:
            host.snapshot()
            host.verify()
            replacing = True
            host.install()
            host.sealed()
        except Exception:
            host.sealed()
            if replacing:
                host.rollback_binaries()
            host.previous_intact()
            record("previous-binaries-restored")
            rolled_back = True
        record("writers-may-resume")
    host.start(rolled_back)
    if rolled_back:
        record("rolled-back")
        raise RuntimeError("candidate installation rolled back")
    record("complete")

class Host:
    def __init__(self, stage, backup, old, version, names):
        self.stage, self.backup = stage, backup
        self.old, self.version, self.names = old, version, names
        self.original = installed(BIN)

    def close(self):
        control("close")
        quiet("systemctl", "stop", *UNITS)
        self.sealed()

    def sealed(self):
        stopped()
        require(inventory() == self.names)
        exclusive_files(self.names, {os.getpid()})

    def locks(self):
        return write_locks(DATA, self.names)

    def snapshot(self):
        self.sealed()
        snapshot(DATA, self.backup, self.names)
        dest = self.backup / "binaries"
        dest.mkdir(mode=0o700)
        for name in BINS:
            if self.original[name] is not None:
                copy_binary(BIN / name, dest / name)
        require(installed(dest) == self.original == installed(BIN))
        self.sealed()

    def verify(self):
        rehearsal(self.backup, self.stage, self.old, self.version)
        self.sealed()

    def install(self):
        for name in BINS:
            copy_binary(self.stage / name, BIN / name)
        require(hashes(self.stage, BINS) == hashes(BIN, BINS))

    def previous_intact(self):
        require(installed(BIN) == self.original)

    def rollback_binaries(self):
        prior = self.backup / "binaries"
        for name in BINS:
            if self.original[name] is None:
                (BIN / name).unlink(missing_ok=True)
                directory_sync(BIN)
            else:
                copy_binary(prior / name, BIN / name)
        self.previous_intact()

    def start(self, rolled_back):
        start(self.old if rolled_back else self.version)

@contextlib.contextmanager
def deployment_lock(state):
    with (state / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield

def main(args):
    stage, sha, version = Path(args[0]), args[1], args[2]
    require(os.geteuid() == 0 and len(args) in (3, 4) and re.fullmatch(r"/tmp/gpui-release\.[A-Za-z0-9]{8}", str(stage)))
    require(stage.resolve(strict=True) == stage and re.fullmatch(r"[a-f0-9]{40}", sha) and re.fullmatch(VERSION, version))
    os.umask(0o077)
    STATE.mkdir(mode=0o700, exist_ok=True)
    checked_config(STATE)
    require(stat.S_IMODE(STATE.stat().st_mode) == 0o700)
    with deployment_lock(STATE), contextlib.ExitStack() as clean:
        state = STATE / "transaction.json"
        previous = json.loads(state.read_text()) if state.exists() else {}
        require(not previous or previous["phase"] in ("complete", "rolled-back"))
        before = live_binaries()
        status = metadata("http://127.0.0.1:8080/api/v1/status")
        old = status.get("version", "")
        require(status.get("status") == "healthy" and re.fullmatch(VERSION, old))
        receipt = STATE / ("rehearsed-" + sha + ".json")
        prior_proof = json.loads(receipt.read_text()) if receipt.exists() else None
        archive = STATE / "artifacts"
        archive.mkdir(mode=0o700, exist_ok=True)
        source = stage
        if len(args) == 3 and prior_proof:
            # Choose exactly the Actions bytes exercised by the real rehearsal.
            source = archive / hashlib.sha256(json.dumps(prior_proof["candidate"], sort_keys=True).encode()).hexdigest()
        stage = Path(quiet("mktemp", "-d", "/tmp/gpui-release.XXXXXXXX"))
        clean.callback(shutil.rmtree, stage)
        for name in CANDIDATE:
            copy_binary(source / name, stage / name)
        proof = evidence(stage, old, version, sha)
        if len(args) == 4:
            backup = Path(args[3])
            require(re.fullmatch(r"/opt/fabushi/gpui-rehearsal-backup\.[A-Za-z0-9]{8}", str(backup)))
            checked_config(backup)
            require(hashes(backup / "binaries", BINS[:2]) == proof["active"])
            rehearsal(backup, stage, old, version)
            require(live_binaries() == before and evidence(stage, old, version, sha) == proof)
            proof["inventory"] = sorted(str(p.relative_to(backup / "sqlite")) for p in (backup / "sqlite").rglob("*") if p.is_file() and p.suffix in (".db", ".sqlite", ".sqlite3"))
            key = hashlib.sha256(json.dumps(proof["candidate"], sort_keys=True).encode()).hexdigest()
            saved = archive / key
            if not saved.exists():
                tmp = Path(tempfile.mkdtemp(dir=archive))
                for name in CANDIDATE:
                    copy_binary(stage / name, tmp / name)
                os.rename(tmp, saved)
                directory_sync(archive)
            require(hashes(saved, CANDIDATE) == proof["candidate"])
            journal(receipt, proof)
            return
        names = inventory()
        if receipt.exists():
            require(json.loads(receipt.read_text()) == {**proof, "inventory": names})
        else:
            # After an attested first cutover, each new build still has to pass
            # both sides of the isolated rehearsal on its own frozen snapshot.
            require(previous.get("phase") == "complete" and previous.get("installed") == proof["active"]
                    and previous.get("inventory") == names)
        miniapp_healthy()
        exclusive_files(names, {pid for pid, _, _ in before})
        control("check")
        require(live_binaries() == before)
        releases = STATE / "releases"
        releases.mkdir(mode=0o700, exist_ok=True)
        backup = releases / (sha + "-" + str(time.time_ns()))
        backup.mkdir(mode=0o700)
        def record(phase):
            entry = {"phase": phase, "backup": str(backup), "commit": sha, "inventory": names}
            if phase == "complete":
                entry["installed"] = hashes(BIN, BINS[:2])
            journal(state, entry)
        cutover(Host(stage, backup, old, version, names), record)

if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except Exception:
        # Host paths, subprocess output, environment and journal entries stay private.
        print("GPUI deployment stopped. Inspect the private host transaction state.", file=sys.stderr)
        sys.exit(1)
