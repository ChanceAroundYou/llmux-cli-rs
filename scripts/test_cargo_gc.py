import fcntl
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import cargo_gc as gc


class CacheTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.debug = self.root / 'target/debug'
        self.deps = self.debug / 'deps'
        self.deps.mkdir(parents=True)
        (self.debug / '.cargo-lock').touch()
        self.inc = self.debug / 'incremental'
        self.inc.mkdir()
        self.old = self.deps / ('old-' + '0'*16)
        self.live = self.deps / ('live-' + '1'*16)
        self.other = self.deps / 'notes'
        for file in (self.old, self.live, self.other):
            file.write_text('cache')

    def test_thresholds(self):
        for size, free, expected in [(8, 11, (False, False)), (9, 11, (True, False)),
                                     (13, 11, (True, True)), (4, 9, (True, True))]:
            self.assertEqual(gc.policy(size*gc.GIB, free*gc.GIB), expected)

    def test_complete_manifest_required(self):
        artifact = json.dumps(dict(reason='compiler-artifact', filenames=[str(self.live)], executable=str(self.live)))
        done = json.dumps(dict(reason='build-finished', success=True))
        for output in ('', artifact, done, artifact+'\n'+done.replace('true','false')):
            with self.assertRaises(ValueError):
                gc.parse(output, self.deps)
        self.assertIn(self.live.name, gc.parse(artifact+'\n'+done, self.deps))

    def run_gc(self, apply=True):
        with patch.object(gc, 'idle', return_value=True), patch.object(gc, 'tracked', return_value=False), patch.object(gc, 'manifest', return_value={self.live.name}):
            gc.collect(self.root, apply, True)

    def test_only_stale_files(self):
        self.run_gc(False)
        self.assertTrue(self.old.exists() and self.inc.exists())
        self.run_gc()
        self.assertTrue(self.live.exists() and self.other.exists())
        self.assertFalse(self.old.exists() or self.inc.exists())

    def test_locked(self):
        with (self.debug / '.cargo-lock').open() as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.run_gc()
        self.assertTrue(self.old.exists() and self.inc.exists())

    def test_redirected_cache(self):
        self.inc.rename(self.root / 'outside')
        self.inc.symlink_to(self.root / 'outside')
        with self.assertRaises(ValueError):
            self.run_gc()
        self.assertTrue(self.old.exists() and (self.root / 'outside').exists())
