#!/usr/bin/env python3
"""Test the packaged menu on a Mac build agent, without starting the product."""
from pathlib import Path
import platform
import plistlib
import subprocess
import sys
import tempfile


def main(bundle):
    if platform.system() != 'Darwin':
        raise SystemExit('Run the native menu test on a macOS builder.')
    library = bundle.resolve(strict=True) / 'Contents/MacOS/Helpers/MyPowerTools Runner.app/Contents/MacOS'
    source = Path(__file__).with_name('RunnerMenuProbe.mm')
    with tempfile.TemporaryDirectory(prefix='mpt-menu-') as folder:
        contents = Path(folder) / 'Probe.app/Contents/MacOS/Helpers/Menu Probe.app/Contents'
        binary = contents / 'MacOS/MenuProbe'
        binary.parent.mkdir(parents=True)
        with (contents / 'Info.plist').open('wb') as stream:
            plistlib.dump(dict(CFBundleExecutable=binary.name, CFBundleIdentifier='test.mpt.menu-probe',
                               CFBundlePackageType='APPL', LSUIElement=True), stream)
        subprocess.run(['xcrun', 'clang++', '-std=c++17', '-fobjc-arc', '-framework', 'Cocoa',
                        str(source), '-L', str(library), '-lMptMacNative', '-rpath', str(library),
                        '-o', str(binary)], check=True)
        subprocess.run([str(binary)], check=True, timeout=20)


if __name__ == '__main__':
    main(Path(sys.argv[1]))
