#!/usr/bin/python3
"""Fault injection against the real cutover, lock, inventory and SQLite backup code."""
import contextlib
import importlib.util
from pathlib import Path
import sqlite3
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("gpui_deploy", Path(__file__).with_name("gpui-deploy.py"))
d = importlib.util.module_from_spec(spec)
spec.loader.exec_module(d)

class Fixture(d.Host):
    def __init__(self, root, fault=""):
        self.root = root
        self.data = root / "data"
        self.data.mkdir()
        self.bin = root / "bin"
        self.bin.mkdir()
        backup = root / "backup"
        backup.mkdir()
        stage = root / "stage"
        stage.mkdir()
        self.fault, self.closed = fault, False
        self.phases = []
        for name in d.BINS:
            (self.bin / name).write_bytes(b"previous")
            (stage / name).write_bytes(b"candidate")
        with patch.object(d, "BIN", self.bin):
            super().__init__(stage, backup, "1.6.4", "2.1.10", sorted(d.PK_FILES))
        for name in self.names:
            with contextlib.closing(sqlite3.connect(self.data / name)) as db:
                db.execute("create table events(n)")
                db.execute("insert into events values (1)")
                db.commit()
        self.foreign = self.data / "foreign.sqlite"
        self.foreign.write_bytes(b"unrelated-service")

    def fail(self, phase):
        if self.fault == phase:
            raise RuntimeError(phase)

    def close(self):
        self.fail("close")
        self.closed = True

    def sealed(self):
        d.require(self.closed)
        if self.fault == "fence-loss" and (self.bin / d.BINS[0]).read_bytes() == b"candidate":
            raise RuntimeError("lost writer fence")

    def snapshot(self):
        super().snapshot()
        self.fail("snapshot")

    def verify(self):
        for n in self.names:
            with contextlib.closing(sqlite3.connect(self.backup / "sqlite" / n)) as copy:
                d.require(copy.execute("select * from events").fetchall() == [(1,)])
        self.fail("verify")

    def install(self):
        if self.fault in ("partial-install", "rollback-fails"):
            d.copy_binary(self.stage / d.BINS[0], self.bin / d.BINS[0])
            raise RuntimeError("partial replacement")
        super().install()

    def rollback_binaries(self):
        self.fail("rollback-fails")
        super().rollback_binaries()

    def start(self, rolled_back):
        self.closed = False
        with contextlib.closing(sqlite3.connect(self.data / self.names[0], timeout=0)) as db:
            db.execute("insert into events values (2)")
            db.commit()
        self.fail("after-write")

    def run(self):
        with patch.object(d, "DATA", self.data), patch.object(d, "BIN", self.bin):
            d.cutover(self, self.phases.append)

class TransactionTests(unittest.TestCase):
    def fixture(self, fault=""):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        return Fixture(Path(tmp.name), fault)

    def test_concurrent_deploy_fails(self):
        h = self.fixture()
        with d.deployment_lock(h.root):
            with self.assertRaises(BlockingIOError):
                with d.deployment_lock(h.root):
                    self.fail("second deploy entered")

    def test_busy_database_aborts_before_snapshot_or_install(self):
        h = self.fixture()
        with contextlib.closing(sqlite3.connect(h.data / h.names[-1])) as writer:
            writer.execute("begin immediate")
            with self.assertRaises(sqlite3.OperationalError):
                h.run()
        self.assertEqual(h.phases, ["closing"])
        self.assertFalse((h.backup / "sqlite").exists())
        self.assertEqual((h.bin / d.BINS[0]).read_bytes(), b"previous")

    def test_inventory_rejects_missing_shared_and_unknown(self):
        import json
        h = self.fixture()
        conf = h.root / "ownership.json"
        with patch.object(d, "CONF", h.root), patch.object(d, "DATA", h.data), patch.object(d, "checked_config", lambda x: x):
            for owned, foreign, ok in [(h.names, ["foreign.sqlite"], True), (h.names, [], False),
                    (h.names, [h.names[0], "foreign.sqlite"], False), (h.names[:1], ["foreign.sqlite"], False)]:
                conf.write_text(json.dumps(dict(writer_units=list(d.UNITS), owned=owned, foreign=foreign, miniapp_health_port=8090)))
                if ok:
                    self.assertEqual(d.inventory(), h.names)
                else:
                    with self.assertRaises(RuntimeError):
                        d.inventory()

    def test_protected_failures_keep_barrier(self):
        for fault in ("close", "rollback-fails", "fence-loss"):
            with self.subTest(fault=fault):
                h = self.fixture(fault)
                with self.assertRaises(RuntimeError):
                    h.run()
                self.assertNotIn("writers-may-resume", h.phases)
                self.assertEqual(h.foreign.read_bytes(), b"unrelated-service")
                if fault == "fence-loss":
                    self.assertEqual((h.bin / d.BINS[0]).read_bytes(), b"candidate")

    def test_snapshot_and_rehearsal_failures_recover_previous_release(self):
        for fault in ("snapshot", "verify"):
            h = self.fixture(fault)
            with self.assertRaises(RuntimeError):
                h.run()
            self.assertEqual(h.phases[-1], "rolled-back")
            self.assertTrue(all((h.bin / n).read_bytes() == b"previous" for n in d.BINS))

    def test_partial_install_restores_all_old_binaries_then_fails(self):
        h = self.fixture("partial-install")
        with self.assertRaises(RuntimeError):
            h.run()
        self.assertEqual(h.phases[-3:], ["previous-binaries-restored", "writers-may-resume", "rolled-back"])
        self.assertTrue(all((h.bin / n).read_bytes() == b"previous" for n in d.BINS))

    def test_legacy_release_without_publisher_restores_absence(self):
        h = self.fixture("partial-install")
        (h.bin / d.BINS[2]).unlink()
        h.original = d.installed(h.bin)
        with self.assertRaises(RuntimeError):
            h.run()
        self.assertFalse((h.bin / d.BINS[2]).exists())
        self.assertEqual(h.phases[-1], "rolled-back")

    def test_real_health_must_pass_behind_ingress(self):
        calls = []
        def gate(version, public=False):
            calls.append(("health", public))
            if public:
                raise RuntimeError("CIMD check failed")
        with patch.object(d, "control", calls.append), patch.object(d, "quiet"), patch.object(d, "healthy", gate):
            with self.assertRaises(RuntimeError):
                d.start("2.1.10")
        self.assertNotIn("open", calls)
        self.assertIn(("health", False), calls)
        self.assertIn(("health", True), calls)

    def test_after_admission_new_writes_survive(self):
        h = self.fixture("after-write")
        with self.assertRaises(RuntimeError):
            h.run()
        self.assertEqual(h.phases[-1], "writers-may-resume")
        self.assertEqual((h.bin / d.BINS[0]).read_bytes(), b"candidate")
        with contextlib.closing(sqlite3.connect(h.data / h.names[0])) as db:
            self.assertEqual(db.execute("select * from events").fetchall(), [(1,), (2,)])

    def test_success_keeps_foreign_data_and_verifiable_frozen_copy(self):
        h = self.fixture()
        h.run()
        self.assertEqual(h.phases[-1], "complete")
        self.assertEqual(h.foreign.read_bytes(), b"unrelated-service")
        self.assertFalse((h.backup / "sqlite" / h.foreign.name).exists())
        for n in h.names:
            with contextlib.closing(sqlite3.connect(h.backup / "sqlite" / n)) as db:
                self.assertEqual(db.execute("pragma integrity_check").fetchall(), [("ok",)])
                self.assertEqual(db.execute("select * from events").fetchall(), [(1,)])

if __name__ == "__main__":
    unittest.main(verbosity=2)
