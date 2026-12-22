"""Manifest failure checks and a relocated installed-bundle journey."""

import argparse
import importlib.util
import json
from pathlib import Path
import select
import shlex
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

REPO = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('local_bundle', REPO / 'scripts/local_bundle.py')
bundle = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bundle)
INSTALLED = None


class Manifest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        (self.root / 'payload').write_text('original')
        self.manifest = dict(format='sqlite-vec-local-bundle/1', artifacts={
            'payload': dict(sha256=bundle.digest(self.root / 'payload'), bytes=8)})
        self.save()

    def save(self):
        (self.root / 'manifest.json').write_text(json.dumps(self.manifest))

    def test_hash_size_missing_and_bad_manifest(self):
        self.assertEqual(bundle.verify(self.root), self.manifest)
        (self.root / 'payload').write_text('tampered')
        with self.assertRaisesRegex(ValueError, 'mismatch'):
            bundle.verify(self.root)
        (self.root / 'payload').write_text('longer tampering')
        with self.assertRaisesRegex(ValueError, 'mismatch'):
            bundle.verify(self.root)
        (self.root / 'payload').unlink()
        with self.assertRaisesRegex(ValueError, 'invalid artifact'):
            bundle.verify(self.root)
        (self.root / 'manifest.json').write_text('[]')
        with self.assertRaisesRegex(ValueError, 'unsupported'):
            bundle.verify(self.root)

    def test_escape_and_symlink_rejected(self):
        self.manifest['artifacts']['../outside'] = self.manifest['artifacts']['payload']
        self.save()
        with self.assertRaisesRegex(ValueError, 'unsafe'):
            bundle.verify(self.root)
        del self.manifest['artifacts']['../outside']
        self.save()
        (self.root / 'link').symlink_to(self.root, target_is_directory=True)
        self.manifest['artifacts']['link/payload'] = self.manifest['artifacts']['payload']
        self.save()
        with self.assertRaisesRegex(ValueError, 'symlink'):
            bundle.verify(self.root)

    def test_existing_destination_and_failure_do_not_publish(self):
        with self.assertRaises(FileExistsError):
            bundle.build(self.root, 'default')
        self.assertEqual((self.root / 'payload').read_text(), 'original')
        destination = self.root / 'failed'
        with patch.object(bundle.subprocess, 'check_output', side_effect=OSError('injected failure')):
            with self.assertRaisesRegex(OSError, 'injected failure'):
                bundle.build(destination, 'default')
        self.assertFalse((destination / 'manifest.json').exists())
        self.assertTrue((destination / 'build.log').exists())

    def test_failed_native_build_retains_log_without_manifest(self):
        destination = self.root / 'native-failure'
        real_run = subprocess.run

        def fail_just(command, **kwargs):
            if command[0] == 'just':
                kwargs['stdout'].write('injected compiler failure\n')
                return subprocess.CompletedProcess(command, 2)
            return real_run(command, **kwargs)

        with patch.object(bundle.subprocess, 'run', side_effect=fail_just):
            with self.assertRaisesRegex(ValueError, 'just failed'):
                bundle.build(destination, 'default')
        self.assertFalse((destination / 'manifest.json').exists())
        self.assertIn('injected compiler failure', (destination / 'build.log').read_text())


@unittest.skipUnless(INSTALLED, 'supply --bundle for installed-bundle integration')
class Installed(unittest.TestCase):
    def run_command(self, command, text=None, expected=0):
        result = subprocess.run([str(p) for p in command], input=text, text=True,
                                capture_output=True, cwd=self.project, timeout=30)
        self.assertEqual(result.returncode, expected, result.stdout + result.stderr)
        return result.stdout

    def test_relocated_write_rollback_restore_cli_mcp_and_c(self):
        with tempfile.TemporaryDirectory(prefix="vec project's-") as temporary:
            self.project = Path(temporary)
            local = self.project / '.sqlite-vec'
            shutil.copytree(INSTALLED, local)
            manifest = bundle.verify(local)
            self.run_command(['python3', local / 'tools/local_bundle.py', 'verify', local])
            shutil.copyfile(local / 'examples/app.py', self.project / 'app.py')
            demo = json.loads(self.run_command(['python3', self.project / 'app.py']))
            self.assertTrue(demo['ok'], demo)
            self.assertEqual([r['id'] for r in demo['neighbors']], [101, 202, 303, 404])
            self.assertEqual([r['distance'] for r in demo['neighbors']], [0, 5, 10, 13])
            self.run_command(['python3', '-O', self.project / 'app.py'], expected=1)
            sqlite = local / 'bin/sqlite3'
            db = self.project / 'app.db'
            self.run_command([sqlite, db], '''.bail on
CREATE TABLE tasks(id INTEGER PRIMARY KEY,title TEXT NOT NULL);
CREATE VIRTUAL TABLE ann USING vec0(v float[2] indexed by hnsw(m=4));
BEGIN;
INSERT INTO tasks VALUES(1,'kept'); INSERT INTO ann VALUES(1,'[1,0]');
SAVEPOINT s; INSERT INTO tasks VALUES(2,'discard'); INSERT INTO ann VALUES(2,'[0,0]');
ROLLBACK TO s; RELEASE s; COMMIT;
BEGIN; INSERT INTO tasks VALUES(3,'discard'); INSERT INTO ann VALUES(3,'[0,0]'); ROLLBACK;
CREATE VIRTUAL TABLE lexical USING fts5(body);
INSERT INTO lexical VALUES('kept');
.backup backup.db
''')
            self.assertEqual(self.run_command([sqlite, db,
                "SELECT title FROM tasks; SELECT rowid FROM ann WHERE v MATCH '[0,0]' AND k=1; SELECT rowid FROM lexical WHERE lexical MATCH 'kept';"]), 'kept\n1\n1\n')
            # SQLite CLI continues across statements unless .bail is enabled; prove that failure exits.
            self.run_command([sqlite, db], '.bail on\nINSERT INTO tasks VALUES(1,\'duplicate\');\n', expected=1)
            self.run_command([sqlite, self.project / 'restored.db'], '.bail on\n.restore backup.db\n')
            self.assertEqual(self.run_command([sqlite, self.project / 'restored.db',
                'PRAGMA integrity_check; SELECT title FROM tasks; SELECT count(*) FROM ann;']), 'ok\nkept\n1\n')
            actual = json.loads(self.run_command([sqlite, '-json', ':memory:',
                'SELECT sqlite_version() AS version, sqlite_source_id() AS source_id;']))[0]
            self.assertEqual(actual['version'], manifest['native_sqlite']['version'])
            self.assertEqual(actual['source_id'], manifest['native_sqlite']['source_id'])
            index_sql = 'CREATE VIRTUAL TABLE iv USING vec0(v float[2] indexed by ivf(nlist=1));'
            self.run_command([sqlite, ':memory:'], '.bail on\n' + index_sql,
                             expected=0 if manifest['features']['ivf'] else 1)
            self.adapter_journey(local, manifest)
            self.c_consumer(local, manifest)

    def adapter_journey(self, local, manifest):
        binary = local / 'bin/vecsearch'
        self.assertIn('bin/vecsearch', manifest['artifacts'])
        self.assertIn('engine/Cargo.lock', manifest['inputs'])
        self.assertIn('bindings/rust/sqlite-vec.c', manifest['inputs'])
        cmd = [binary, '--data-dir', self.project / 'search data']
        cli = cmd + ['--format', 'json']
        self.run_command(cli + ['create', 'demo', '{"mappings":{"properties":{"node_type":{"type":"keyword"}}}}'])
        self.run_command(cli + ['bulk', 'demo'], '''{"index":{"_id":"graph"}}
{"node_type":"Function","edge_type":"CALLS","nodes":[1,2,3],"edges":[[10,1,2],[11,2,3]]}
''')
        hit = json.loads(self.run_command(cli + ['search', 'demo', '{"query":{"term":{"node_type":"Function"}}}']))
        self.assertEqual(hit['hits']['hits'][0]['_id'], 'graph')
        doc = json.loads(self.run_command(cli + ['get', 'demo', 'graph']))
        self.assertEqual(doc['_source']['nodes'], [1, 2, 3])
        query = dict(version='g2/1', node_type='Function', edge_type='CALLS', direction='out',
                     source=1, target=3, work=1000000, bytes=65536)
        witness = json.loads(self.run_command(cli + ['witness', 'demo', json.dumps(query)]))
        self.assertEqual(witness['path'], [[1, None], [2, 10], [3, 11]])
        with subprocess.Popen(cmd + ['mcp'], cwd=self.project, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as proc:
            def send(message):
                proc.stdin.write(message + '\n')
                proc.stdin.flush()

            def receive(request_id):
                if not select.select([proc.stdout], [], [], 10)[0]:
                    proc.kill()
                    self.fail(f'MCP request {request_id} timed out')
                response = json.loads(proc.stdout.readline())
                self.assertEqual(response['id'], request_id, response)
                return response

            def rpc(request_id, method, **params):
                send(json.dumps(dict(jsonrpc='2.0', id=request_id, method=method, params=params)))
                return receive(request_id)

            try:
                init = rpc(1, 'initialize', protocolVersion='2025-11-25', capabilities={},
                           clientInfo=dict(name='bundle-test', version='1'))
                self.assertEqual(init['result']['serverInfo']['name'], 'vecsearch')
                send(json.dumps(dict(jsonrpc='2.0', method='notifications/initialized')))
                tools = rpc(2, 'tools/list')['result']['tools']
                self.assertEqual({t['name'] for t in tools},
                                 {'indices', 'search', 'identifier', 'get', 'fetch', 'traverse', 'reach', 'witness'})
                denied = rpc(3, 'tools/call', name='bulk', arguments=dict(index='demo', ndjson=''))
                self.assertEqual(denied['error']['code'], -32602)
                send(r'{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"traverse",'
                     r'"arguments":{"index":"demo","query":{"ids":[1],"\u0069ds":[2]}}}}')
                self.assertEqual(receive(4)['error']['code'], -32600)
                result = rpc(5, 'tools/call', name='witness', arguments=dict(index='demo', query=query))
                self.assertEqual(result['result']['structuredContent'], witness)
            finally:
                proc.stdin.close()
            self.assertEqual(proc.wait(timeout=10), 0, proc.stderr.read())

    def c_consumer(self, local, manifest):
        source = self.project / 'consumer.c'
        source.write_text('''#include <assert.h>
#include "sqlite3.h"
#include "sqlite-vec.h"
int main(void){sqlite3 *db=0;sqlite3_stmt *s=0;
assert(sqlite3_open(":memory:",&db)==0);assert(sqlite3_vec_init(db,0,0)==0);
assert(sqlite3_prepare_v2(db,"SELECT vec_version()",-1,&s,0)==0);
assert(sqlite3_step(s)==SQLITE_ROW);sqlite3_finalize(s);assert(sqlite3_close(db)==0);}
''')
        for extension in [local / 'lib/libsqlite_vec0.a',local / 'src/sqlite-vec.c']:
            command = ['cc','-DSQLITE_CORE','-DSQLITE_VEC_STATIC','-I'+str(local/'include'),source,
                       extension,local/'src/sqlite3.c','-lm','-o',self.project/'consumer']
            command[1:1] = shlex.split(manifest['native_cflags'])
            if bundle.sys.platform.startswith('linux'):
                command += ['-ldl','-lpthread']
            self.run_command(command)
            self.run_command([self.project / 'consumer'])


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--bundle', type=Path)
    args, remaining = parser.parse_known_args()
    INSTALLED = args.bundle.resolve() if args.bundle else None
    # The decorator is evaluated before parsing; select the integration class explicitly.
    Installed.__unittest_skip__ = INSTALLED is None
    unittest.main(argv=[__file__,*remaining])
