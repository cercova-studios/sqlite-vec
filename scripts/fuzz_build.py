"""Build the repository's existing libFuzzer targets."""

import os
from pathlib import Path
import shlex
import shutil
import subprocess

from build_native import HEADER, SOURCES, SQLITE, SYSTEM, VENDOR_HEADERS, produce, run


def main():
    windows = SYSTEM == 'Windows'
    directory = Path('tests/fuzz')
    candidates = ('/opt/homebrew/opt/llvm/bin/clang', '/usr/local/opt/llvm/bin/clang',
                  'clang-18', 'clang-17', 'clang')
    cc = shlex.split(os.getenv('FUZZ_CC') or next(
        (tool for tool in candidates if shutil.which(tool)), 'clang'))
    sanitizers = '-fsanitize=address,fuzzer' if windows else '-fsanitize=address,undefined,fuzzer'
    linker = '-Wl,-ld_classic' if SYSTEM == 'Darwin' else ''
    flags = [*shlex.split(os.getenv('FUZZ_SANITIZERS', sanitizers)),
             '-I.', '-Ivendor', '-DSQLITE_CORE', '-g',
             *shlex.split(os.getenv('FUZZ_LDFLAGS', linker))]
    if not windows:
        flags.append('-DSQLITE_VEC_ENABLE_DISKANN=1')
    for source in sorted(directory.glob('*.c')):
        suffix = '.exe' if windows else ''
        target = directory / 'targets' / (source.stem.replace('-', '_') + suffix)
        extra = []
        if not windows and source.stem.startswith('rescore-'):
            extra.append('-DSQLITE_VEC_ENABLE_RESCORE')
        if not windows and source.stem in ('rescore-quantize', 'rescore-quantize-edge'):
            extra.append('-DSQLITE_VEC_TEST')
        try:
            produce(target, [*SOURCES, HEADER, SQLITE, *VENDOR_HEADERS, source, Path(__file__)],
                    lambda out: run(*cc, *flags, *extra, SQLITE, SOURCES[0], source, '-o', out))
        except subprocess.CalledProcessError:
            if not windows:
                raise
            print(f'Warning: failed to build {target.name} (best effort)', flush=True)


if __name__ == '__main__':
    main()
