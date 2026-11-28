"""Build the SQLite 3.45.3 Emscripten distribution with sqlite-vec built in."""

from pathlib import Path
import shutil
import sys
from tempfile import TemporaryDirectory

from build_native import HEADER, ROOT, SOURCES, produce, run

URL = 'https://www.sqlite.org/2024/sqlite-src-3450300.zip'


def build(prefix):
    build_dir = prefix / '.build'
    wasm = prefix / '.wasm'
    archive = build_dir / 'sqlite-src.zip'
    produce(archive, [Path(__file__)], lambda out: run('curl', '-fLSs', '-o', out, URL))
    upstream = build_dir / 'sqlite-src-3450300'
    if not (upstream / 'configure').is_file():
        with TemporaryDirectory(dir=build_dir) as temporary:
            run('unzip', '-q', archive, '-d', temporary)
            (Path(temporary) / upstream.name).rename(upstream)
    if not (upstream / 'sqlite3.c').is_file():
        run('./configure', '--enable-all', cwd=upstream)
        # SQLite owns this generated Makefile and its Emscripten targets.
        run('make', 'sqlite3.c', cwd=upstream)

    library = wasm / 'libsqlite_vec.wasm.a'
    entry = Path('examples/wasm/wasm.c')

    def compile_library(output):
        objects = [output.parent / name for name in ('wasm.o', 'sqlite-vec.o')]
        for source, obj in zip([entry, SOURCES[0]], objects):
            run('emcc', '-O3', '-I.', '-Ivendor', '-DSQLITE_CORE', '-c', source, '-o', obj)
        run('emar', 'rcs', output, *objects)

    inputs = [*SOURCES, HEADER, entry, Path('vendor/sqlite3.h'), Path(__file__)]
    produce(library, inputs, compile_library)
    names = ['sqlite3.mjs', 'sqlite3.wasm']
    # SQLite's build resolves this setting from its own ext/wasm directory.
    run('make', f'sqlite3_wasm_extra_init.c={library.resolve()}',
        *(f'jswasm/{name}' for name in names), cwd=upstream / 'ext/wasm')
    for name in names:
        source = upstream / 'ext/wasm/jswasm' / name
        produce(wasm / name, [source], lambda out: shutil.copyfile(source, out))


if __name__ == '__main__':
    if Path.cwd() != ROOT:
        sys.exit('run the WASM recipe from the repository root')
    build(Path(sys.argv[1]).absolute())
