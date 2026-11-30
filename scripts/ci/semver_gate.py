"""Public-API gate for the semver-stable crates, using only stdlib plus cargo-semver-checks.

Compares `gaze-pii` and `gaze-types` at HEAD against the commit the change lands on.
A breaking change fails unless the change declares it: before 1.0 with an added
changelog fragment line starting `- **Breaking:**`, from 1.0 only together with a
major version bump. See docs/reference/api-stability.md.
"""
import argparse
from pathlib import Path
import subprocess
import sys
import tomllib

from ci_gate import workspace

ROOT = Path(__file__).resolve().parents[2]
STABLE_CRATES = ['gaze-pii', 'gaze-types']
VERSION_MANIFEST = 'crates/gaze/Cargo.toml'
BREAKING_MARKER = '- **Breaking:**'


def git(*args):
    return subprocess.check_output(['git', *args], cwd=ROOT, text=True)


def baseline(event, base=''):
    """The commit this change lands on."""
    if event in {'pull_request', 'merge_group'}:
        # A PR checkout is the synthetic merge commit and a merge-group head merges
        # one entry onto the previous one; either way the first parent is the base.
        return git('rev-parse', 'HEAD^1').strip()
    if event == 'workflow_dispatch':
        # Cover every commit a dispatched branch adds to main, not only its tip.
        head = git('rev-parse', 'HEAD').strip()
        fork = git('merge-base', 'HEAD', 'origin/main').strip()
        return fork if fork != head else git('rev-parse', 'HEAD^1').strip()
    if event == 'push':
        if not base or set(base) == {'0'}:
            raise ValueError('push needs a base commit')
        return base
    raise ValueError(f'unsupported event: {event}')


def major(manifest_text):
    return int(tomllib.loads(manifest_text)['package']['version'].split('.')[0])


def declares_breaking(diff):
    """True when a `git diff -U0` of changelog.d adds a `- **Breaking:**` line.

    Only added lines count, so editing a fragment that already declares a break
    does not declare a new one. The fragment README is not a fragment.
    """
    path = None
    for line in diff.splitlines():
        if line.startswith('+++ '):
            path = line[len('+++ b/'):] if line.startswith('+++ b/') else None
        elif (line.startswith('+' + BREAKING_MARKER) and path
              and path.endswith('.md') and Path(path).name != 'README.md'):
            return True
    return False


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
    missing = set(STABLE_CRATES) - set(workspace()[0].values())
    if missing:
        # cargo-semver-checks silently skips unknown packages.
        raise SystemExit(f'stable crates missing from the workspace: {sorted(missing)}')
    base = baseline(args.event, args.base)
    declared = declares_breaking(git('diff', '-U0', base, 'HEAD', '--', 'changelog.d/'))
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
