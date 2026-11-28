"""Build native artifacts for the repository's just recipes."""

import argparse
from datetime import datetime
import os
from pathlib import Path
import platform
import shlex
import shutil
import string
import subprocess
import sys
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parents[1]
VEC = Path('sqlite-vec.c')
HEADER = Path('sqlite-vec.h')
SQLITE = Path('vendor/sqlite3.c')
VENDOR_HEADERS = [Path('vendor/sqlite3.h'), Path('vendor/sqlite3ext.h')]
SOURCES = [VEC, *sorted(ROOT.glob('sqlite-vec-*.c'))]
BUILD_SCRIPT = Path('scripts/build_native.py')
SYSTEM = platform.system()
SUFFIX = {'Darwin': 'dylib', 'Windows': 'dll'}.get(SYSTEM, 'so')
LINK_LIBS = ['-lm', '-ldl', '-lpthread'] if SYSTEM == 'Linux' else []


def run(*command, cwd=ROOT):
    print(shlex.join(map(str, command)), file=sys.stderr, flush=True)
    subprocess.run(command, cwd=cwd, check=True)


def produce(target, inputs, build, *, force=False):
    latest = max(path.stat().st_mtime_ns for path in [*inputs, BUILD_SCRIPT])
    if not force and target.is_file() and target.stat().st_mtime_ns >= latest:
        return
    target.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(prefix='.build-', dir=target.parent) as work:
        pending = Path(work).absolute() / target.name
        build(pending)
        pending.replace(target)


def header(*, force=False):
    version_file = Path('VERSION')
    template = Path('sqlite-vec.h.tmpl')

    def generate(output):
        version = version_file.read_text().strip()
        major, minor, patch = version.split('-', 1)[0].split('.')
        date = datetime.fromtimestamp(version_file.stat().st_mtime).astimezone()
        revision = subprocess.check_output(
            ['git', 'log', '-1', '--format=%H', '--', 'VERSION'], text=True,
        ).strip()
        output.write_text(string.Template(template.read_text()).substitute(
            VERSION=version, VERSION_MAJOR=major, VERSION_MINOR=minor, VERSION_PATCH=patch,
            SOURCE=revision, DATE=date.strftime('%FT%TZ%z'),
        ))

    produce(HEADER, [version_file, template], generate, force=force)


def cflags(cc):
    flags = shlex.split(os.getenv('CFLAGS', ''))
    if not os.getenv('OMIT_SIMD'):
        if SYSTEM == 'Darwin':
            flags += {
                'arm64': ['-mcpu=apple-m1', '-DSQLITE_VEC_ENABLE_NEON'],
                'x86_64': ['-mavx', '-mavx2', '-DSQLITE_VEC_ENABLE_AVX'],
            }.get(platform.machine(), [])
        elif SYSTEM == 'Linux' and not any('android' in word for word in cc):
            cpuinfo = Path('/proc/cpuinfo')
            if cpuinfo.is_file() and 'avx2' in cpuinfo.read_text().split():
                flags += ['-mavx', '-mavx2', '-DSQLITE_VEC_ENABLE_AVX']
            target = subprocess.check_output([*cc, '-dumpmachine'], text=True).strip()
            if target.startswith('aarch64-'):
                flags += ['-DSQLITE_VEC_ENABLE_NEON']
    if os.getenv('USE_BREW_SQLITE'):
        flags += ['-I/opt/homebrew/opt/sqlite/include', '-L/opt/homebrew/opt/sqlite/lib']
    return flags


def amalgamate(output):
    with output.open('wb') as stream:
        subprocess.run([sys.executable, 'scripts/amalgamate.py', VEC], stdout=stream, check=True)


def native(target, prefix):
    if target == 'header':
        header()
        return
    if target == 'refresh-header':
        header(force=True)
        return
    if target == 'amalgamation':
        produce(prefix / VEC, [*SOURCES, Path('scripts/amalgamate.py')], amalgamate)
        return
    if target == 'hybrid':
        run('cargo', 'build', '--release', '--manifest-path', 'lance/Cargo.toml')
        stem = 'sqlite_vec_lance' if SYSTEM == 'Windows' else 'libsqlite_vec_lance'
        source = Path(os.environ.get('CARGO_TARGET_DIR', 'lance/target')) / 'release' / f'{stem}.{SUFFIX}'
        produce(prefix / f'vec0_lance.{SUFFIX}', [source], lambda out: shutil.copyfile(source, out))
        return

    header()
    if target == 'rust-deps':
        rust = Path('bindings/rust')
        native('amalgamation', rust)
        for source in [HEADER, *VENDOR_HEADERS, Path('LICENSE-MIT'), Path('LICENSE-APACHE')]:
            produce(rust / source.name, [source], lambda out: shutil.copyfile(source, out))
        return

    cc = shlex.split(os.getenv('CC', 'cl.exe' if SYSTEM == 'Windows' else 'cc'))
    if target == 'native-cflags':
        print(shlex.join(cflags(cc)))
        return

    inputs = [*SOURCES, HEADER, *VENDOR_HEADERS]
    if target == 'loadable' and SYSTEM == 'Windows' and cc[-1].lower() in ('cl', 'cl.exe'):
        def compile_msvc(out):
            run(*cc, '/nologo', '/W4', '/O2', '/LD', f'/I{ROOT / "vendor"}',
                *cflags(cc), ROOT / VEC, f'/Fe{out}', cwd=out.parent)
        produce(prefix / 'vec0.dll', inputs, compile_msvc)
    elif target == 'loadable':
        libs = ['-lm'] if SYSTEM == 'Linux' else []
        produce(prefix / f'vec0.{SUFFIX}', inputs, lambda out: run(
            *cc, '-fPIC', '-shared', '-Wall', '-Wextra', '-Ivendor', '-O3',
            *cflags(cc), VEC, *libs, '-o', out))
    elif target == 'static':
        def compile_static(out):
            obj = out.parent / 'vec.o'
            run(*cc, '-Ivendor', '-O3', *cflags(cc), '-DSQLITE_CORE', '-DSQLITE_VEC_STATIC',
                '-c', VEC, '-o', obj)
            run(*shlex.split(os.getenv('AR', 'ar')), 'rcs', out, obj)
        produce(prefix / 'libsqlite_vec0.a', inputs, compile_static)
        produce(prefix / HEADER, [HEADER], lambda out: shutil.copyfile(HEADER, out))
    elif target == 'cli':
        cli_sources = [SQLITE, Path('vendor/shell.c'), VEC, Path('examples/sqlite3-cli/core_init.c')]
        name = 'sqlite3.exe' if SYSTEM == 'Windows' else 'sqlite3'
        produce(prefix / name, [*inputs, *cli_sources], lambda out: run(
            *cc, '-O2', '-g', '-DSQLITE_CORE', '-DSQLITE_EXTRA_INIT=core_init',
            '-DSQLITE_THREADSAFE=0', '-Ivendor', '-I.', *cflags(cc), *cli_sources,
            *LINK_LIBS, '-o', out))
    elif target == 'test-unit':
        sources = [Path('tests/test-unit.c'), SQLITE]
        name = 'test-unit.exe' if SYSTEM == 'Windows' else 'test-unit'
        executable = (prefix / name).absolute()
        produce(executable, [*inputs, *sources], lambda out: run(
            *cc, '-DSQLITE_CORE', '-DSQLITE_VEC_TEST', '-DSQLITE_VEC_EXPERIMENTAL_IVF_ENABLE=1',
            *sources, '-I.', '-Ivendor', *cflags(cc), *LINK_LIBS, '-o', out), force=True)
        run(executable)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--prefix', type=Path, default=Path('dist'))
    parser.add_argument('targets', nargs='+', choices=(
        'header', 'refresh-header', 'native-cflags', 'loadable', 'static', 'cli',
        'test-unit', 'amalgamation', 'rust-deps', 'hybrid',
    ))
    args = parser.parse_args()
    os.chdir(ROOT)
    if args.prefix.resolve() == ROOT and 'amalgamation' in args.targets:
        parser.error('amalgamation output must not overwrite sqlite-vec.c')
    try:
        for target in args.targets:
            native(target, args.prefix)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        print(f'native build: {error}', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
