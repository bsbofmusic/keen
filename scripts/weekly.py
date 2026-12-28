"""Check paired Turso pins or prepare the next Linux release in a clean checkout."""
import datetime
import re
import subprocess
import sys
import tomllib
from pathlib import Path


def git(*args):
    return subprocess.check_output(['git', *args], text=True).strip()


def version(tag):
    if not re.fullmatch(r'v\d+\.\d+\.\d+', tag):
        raise SystemExit(f'Expected a stable release tag, got {tag!r}')
    return tuple(map(int, tag[1:].split('.')))


def replace(path, old, new):
    file = Path(path)
    text = file.read_text()
    if text.count(old) != 1:
        raise SystemExit(f'Expected one {old!r} in {path}')
    file.write_text(text.replace(old, new))


def prepare(previous, current):
    major, minor, patch = version(previous)
    if version(current) < (major, minor, patch):
        raise SystemExit('The checkout is older than the published release')
    git('merge-base', '--is-ancestor', previous, 'HEAD')
    if previous == current:
        paths = ['Cargo.toml', 'Cargo.lock', 'crates/*/Cargo.toml', 'crates/*/src/**',
                 'crates/*/build.rs', 'Dockerfile']
        if not git('diff', '--name-only', previous, 'HEAD', '--', *paths):
            return
        current = f'v{major}.{minor}.{patch + 1}'
        if git('tag', '--list', current):
            raise SystemExit(f'{current} already exists, refusing to move it')
        replace('Cargo.toml', f'\nversion = "{previous[1:]}"', f'\nversion = "{current[1:]}"')
        replace('Dockerfile', f'ARG KEEN_VERSION={previous}\n', f'ARG KEEN_VERSION={current}\n')
        url = 'https://github.com/bsbofmusic/keen'
        heading = f'\n## [{previous}]'
        replace('CHANGELOG.md', heading,
                f'\n## [{current}]({url}/releases/tag/{current}) ({datetime.date.today()})\n\n'
                f'[Changes since {previous}]({url}/compare/{previous}...{current})\n' + heading)
        subprocess.run(['cargo', 'update', '--workspace'], check=True)
    elif git('tag', '--list', current) and git('rev-parse', current + '^{commit}') != git('rev-parse', 'HEAD'):
        raise SystemExit(f'{current} points to a different commit')
    print(current)


if __name__ == '__main__':
    workspace = tomllib.loads(Path('Cargo.toml').read_text())['workspace']
    deps = workspace['dependencies']
    core = deps['turso_core']['version']
    if not core.startswith('=') or core != deps['turso_sqlite']:
        raise SystemExit('Pin turso_core and turso_sqlite to the same exact version')
    tag = 'v' + workspace['package']['version']
    if sys.argv[1] == '--check':
        print(tag)
    else:
        prepare(sys.argv[1], tag)
