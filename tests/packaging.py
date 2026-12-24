"""Build isolated consumers; never overwrite a developer's generated artifacts."""
from pathlib import Path
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest

REPO = Path(__file__).resolve().parents[1]
PROBE = r'''
#include <assert.h>
#include <string.h>
#include "sqlite3.h"
#include "sqlite-vec.h"
int main(void) {
  sqlite3 *db = 0;
  sqlite3_stmt *stmt = 0;
  assert(sqlite3_open(":memory:", &db) == SQLITE_OK);
  assert(sqlite3_vec_init(db, 0, 0) == SQLITE_OK);
  assert(sqlite3_exec(db,
      "CREATE VIRTUAL TABLE t USING vec0(v float[2] indexed by hnsw(m=4));"
      "INSERT INTO t(rowid,v) VALUES(1,'[0,0]'),(2,'[1,0]');"
      "CREATE TABLE e(id,src,dst); INSERT INTO e VALUES(7,1,2);",
      0, 0, 0) == SQLITE_OK);
  assert(sqlite3_prepare_v2(db,
      "SELECT rowid FROM t WHERE v MATCH '[1,0]' AND k=1", -1, &stmt, 0) == SQLITE_OK);
  assert(sqlite3_step(stmt) == SQLITE_ROW && sqlite3_column_int64(stmt, 0) == 2);
  sqlite3_finalize(stmt);
  assert(sqlite3_prepare_v2(db,
      "SELECT graph_witness('e','src','dst','id',1,2,1000,65536)", -1, &stmt, 0) == SQLITE_OK);
  assert(sqlite3_step(stmt) == SQLITE_ROW);
  assert(strcmp((const char *)sqlite3_column_text(stmt, 0), "[[1,null],[2,7]]") == 0);
  sqlite3_finalize(stmt);
  assert(sqlite3_close(db) == SQLITE_OK);
}
'''


class Packaging(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='sqlite-vec-package-')
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        names = subprocess.check_output(['git','ls-files','sqlite-vec*.c'],cwd=REPO,text=True).splitlines()
        names.append('examples/sqlite3-cli/core_init.c')
        # Committed native inputs isolate build-recipe regressions from C edits.
        for name in names:
            data = subprocess.check_output(['git','show','HEAD:'+name],cwd=REPO)
            (self.root/name).parent.mkdir(parents=True,exist_ok=True)
            (self.root/name).write_bytes(data)
        for name in ['justfile', 'VERSION', 'sqlite-vec.h.tmpl', 'scripts/build_native.py',
                     'scripts/amalgamate.py']:
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(REPO / name, path)
        (self.root/'vendor').mkdir()
        for name in ['sqlite3.c','sqlite3.h','sqlite3ext.h','shell.c']:
            shutil.copyfile(REPO/'vendor'/name,self.root/'vendor'/name)
        shutil.copyfile(REPO/'sqlite-vec.h',self.root/'sqlite-vec.h')
        for name in ['LICENSE-MIT','LICENSE-APACHE']:
            shutil.copyfile(REPO/name,self.root/name)

    def run_command(self, command, *, env=None, expected=0):
        result = subprocess.run(command,cwd=self.root, env=env, capture_output=True, text=True)
        self.assertEqual(result.returncode, expected, result.stdout + '\n' + result.stderr)
        return result

    def consumer(self, folder, source):
        (folder/'consumer.c').write_text(PROBE)
        command = ['cc','-DSQLITE_CORE','-DSQLITE_VEC_STATIC','-I'+str(folder),
                   '-I'+str(self.root/'vendor'),str(folder/'consumer.c'),str(source),
                   str(self.root/'vendor/sqlite3.c'),'-lm','-o',str(folder/'consumer')]
        if sys.platform.startswith('linux'):
            command += ['-ldl','-lpthread']
        self.run_command(command)
        self.run_command([str(folder/'consumer')])

    def test_rust_staging_is_standalone_and_tracks_features(self):
        rust = self.root / 'bindings/rust'
        command = ['just', 'rust-deps']
        self.run_command(command)
        self.consumer(rust, rust / 'sqlite-vec.c')
        before = (rust / 'sqlite-vec.c').stat().st_mtime_ns
        self.run_command(command)
        self.assertEqual((rust / 'sqlite-vec.c').stat().st_mtime_ns, before)
        os.utime(self.root / 'sqlite-vec-graph.c', None)
        self.run_command(command)
        self.assertGreater((rust / 'sqlite-vec.c').stat().st_mtime_ns, before)

    def test_static_consumer_and_incremental_inputs(self):
        command = ['just', 'static']
        self.run_command(command)
        dist = self.root / 'dist'
        archive = dist / 'libsqlite_vec0.a'
        before = archive.stat().st_mtime_ns
        os.utime(dist, None)
        self.run_command(command)
        self.assertEqual(archive.stat().st_mtime_ns, before)
        self.assertTrue((dist / 'sqlite-vec.h').is_file())
        self.consumer(dist, archive)

    def test_native_flags_do_not_depend_on_build_host_cpu(self):
        probe = """
import runpy
import sys
from unittest.mock import patch

host = sys.argv[1]
sys.argv = ['scripts/build_native.py', 'native-cflags']
with patch('platform.system', return_value='Darwin'), patch('platform.machine', return_value=host):
    runpy.run_path(sys.argv[0], run_name='__main__')
"""
        env = os.environ | {'CFLAGS': '-O2 -DSQLITE_ENABLE_FTS5'}
        env.pop('OMIT_SIMD', None)
        env.pop('USE_BREW_SQLITE', None)
        for host in ('arm64', 'x86_64'):
            with self.subTest(host=host):
                output = self.run_command([sys.executable, '-c', probe, host], env=env)
                self.assertEqual(output.stdout.strip(), env['CFLAGS'])
                output = self.run_command(
                    [sys.executable, '-c', probe, host], env=env | {'OMIT_SIMD': '1'},
                )
                self.assertEqual(
                    output.stdout.strip(), env['CFLAGS'] + ' -DSQLITE_VEC_OMIT_SIMD',
                )

    def test_native_builds_track_included_modules(self):
        command = ['just', 'loadable', 'static', 'cli']
        self.run_command(command)
        dist = self.root / 'dist'
        targets = [next(dist.glob('vec0.*')), dist / 'libsqlite_vec0.a', dist / 'sqlite3']
        before = [target.stat().st_mtime_ns for target in targets]
        os.utime(self.root / 'sqlite-vec-graph.c', None)
        self.run_command(command)
        for target, timestamp in zip(targets, before):
            self.assertGreater(target.stat().st_mtime_ns, timestamp, target)

    def test_cli_builds_once_and_skips_unchanged_inputs(self):
        compiler = shutil.which('cc')
        self.assertIsNotNone(compiler)
        calls = self.root/'compiler-calls.jsonl'
        wrapper = self.root/'record-cc'
        wrapper.write_text(
            '#!/usr/bin/env python3\nimport json, os, sys\n'
            f'with open({str(calls)!r}, "a") as log:\n'
            '    log.write(json.dumps(sys.argv[1:]) + "\\n")\n'
            f'os.execv({compiler!r}, [{compiler!r}, *sys.argv[1:]])\n')
        wrapper.chmod(0o755)
        command = ['just', 'cli']
        env = os.environ | {'CC': str(wrapper)}
        self.run_command(command, env=env)
        recorded = [json.loads(line) for line in calls.read_text().splitlines()]
        builds = [args for args in recorded if '-o' in args]
        links = [args for args in builds if Path(args[args.index('-o')+1]).name == 'sqlite3']
        self.assertEqual(len(links),1,'CLI output must be compiled/linked exactly once')
        self.assertEqual(len(builds),1,'CLI must not build unused intermediate objects')
        target = self.root/'dist/sqlite3'
        identity = (target.stat().st_mtime_ns,target.read_bytes())
        self.run_command(command, env=env)
        repeated = [json.loads(line) for line in calls.read_text().splitlines()]
        self.assertEqual([args for args in repeated if '-o' in args],builds)
        self.assertEqual((target.stat().st_mtime_ns,target.read_bytes()),identity)
        os.utime(target.parent,None)
        self.run_command(command, env=env)
        self.assertEqual(target.stat().st_mtime_ns, identity[0])
        for name in ['sqlite-vec.h', 'vendor/sqlite3.c', 'vendor/sqlite3.h',
                     'vendor/sqlite3ext.h', 'vendor/shell.c', 'examples/sqlite3-cli/core_init.c']:
            with self.subTest(input=name):
                before = target.stat().st_mtime_ns
                os.utime(self.root / name, None)
                self.run_command(command, env=env)
                self.assertGreater(target.stat().st_mtime_ns, before)
        result = self.run_command([str(target),'-batch','-bail',':memory:',
                                   'SELECT sqlite_version(),vec_version();'])
        self.assertEqual(result.stdout.strip(),
                         '3.45.3|v'+(self.root/'VERSION').read_text().strip())

        failed = self.root / 'fail-cc'
        failed.write_text(
            '#!/usr/bin/env python3\nimport os, pathlib, sys\n'
            f'if "-o" not in sys.argv: os.execv({compiler!r}, [{compiler!r}, *sys.argv[1:]])\n'
            'pathlib.Path(sys.argv[sys.argv.index("-o") + 1]).write_bytes(b"partial")\n'
            'sys.exit(1)\n')
        failed.chmod(0o755)
        before = (target.stat().st_mtime_ns, target.read_bytes())
        os.utime(self.root / 'vendor/shell.c', None)
        self.run_command(command, env=os.environ | {'CC': str(failed)}, expected=1)
        self.assertEqual((target.stat().st_mtime_ns, target.read_bytes()), before)
        self.assertEqual(list(target.parent.glob('.build-*')), [])


if __name__ == '__main__':
    unittest.main()
