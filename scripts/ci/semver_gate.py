"""Public-API gate for the semver-stable crates, using only stdlib plus cargo-semver-checks.

Compares `gaze-pii` and `gaze-types` at HEAD against the commit the change lands on.
A breaking change fails unless the change declares it: before 1.0 with a changelog
fragment entry starting `**Breaking:**`, from 1.0 only together with a major version
bump. See docs/reference/api-stability.md.
"""
import argparse
from pathlib import Path
import subprocess
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[2]
STABLE_CRATES = ['gaze-pii', 'gaze-types']
VERSION_MANIFEST = 'crates/gaze/Cargo.toml'
BREAKING_MARKER = '- **Breaking:**'


def git(*args):
    return subprocess.check_output(['git', *args], cwd=ROOT, text=True)


def baseline(event, base=''):
    """The commit this change lands on: a PR's base parent, or the event's base."""
    if event in {'pull_request', 'workflow_dispatch'}:
        # PR checkouts are the synthetic merge commit; its first parent is the base.
        return git('rev-parse', 'HEAD^1').strip()
    if event in {'merge_group', 'push'}:
        if not base or set(base) == {'0'}:
            raise ValueError(f'{event} needs a base commit')
        return base
    raise ValueError(f'unsupported event: {event}')


def major(manifest_text):
    return int(tomllib.loads(manifest_text)['package']['version'].split('.')[0])


def declared_breaking(base):
    paths = git('diff', '--name-only', '--diff-filter=AM', base, 'HEAD', '--', 'changelog.d/').split()
    return any(
        line.startswith(BREAKING_MARKER)
        for path in paths
        if path.endswith('.md') and Path(path).name != 'README.md'
        for line in (ROOT / path).read_text().splitlines()
    )


def release_type(declared, base_major, head_major):
    """`major` lets cargo-semver-checks accept a break; `minor` fails on one."""
    if head_major == 0:
        return 'major' if declared else 'minor'
    return 'major' if head_major > base_major else 'minor'


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--event', required=True)
    parser.add_argument('--base', default='')
    args = parser.parse_args()
    base = baseline(args.event, args.base)
    declared = declared_breaking(base)
    kind = release_type(declared, major(git('show', f'{base}:{VERSION_MANIFEST}')),
                        major((ROOT / VERSION_MANIFEST).read_text()))
    print(f'baseline {base}; declared breaking change: {declared}; release type {kind}', flush=True)
    command = ['cargo', 'semver-checks', 'check-release', '--baseline-rev', base,
               '--release-type', kind]
    for crate in STABLE_CRATES:
        command += ['--package', crate]
    return subprocess.call(command, cwd=ROOT)


if __name__ == '__main__':
    sys.exit(main())
