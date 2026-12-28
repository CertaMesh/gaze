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
        # A PR checkout is the synthetic merge commit, and the queue's MERGE method
        # merges each entry onto the previous one; either way the first parent is
        # the base. Any other shape would hide all but the last commit.
        if len(git('rev-list', '--parents', '-n1', 'HEAD').split()) != 3:
            raise ValueError(f'{event} HEAD is not a merge commit')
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


def version(manifest_text):
    return tomllib.loads(manifest_text)['package']['version']


def declares_breaking(diff):
    """True when a `git diff -U0` of changelog.d adds more `- **Breaking:**` lines than it removes.

    Counting the net keeps an edit or reword of an existing declaration from
    declaring a new break. The fragment README is not a fragment.
    """
    path = None
    net = 0
    header = False
    for line in diff.splitlines():
        if line.startswith('diff --git '):
            # File headers sit between `diff --git` and the first hunk; a fragment
            # line such as `-- a/x` shows up in a hunk as `--- a/x` and is content.
            header, path = True, None
        elif line.startswith('@@'):
            header = False
        elif header and line.startswith('--- '):
            path = line[len('--- a/'):] if line.startswith('--- a/') else None
        elif header and line.startswith('+++ '):
            path = line[len('+++ b/'):] if line.startswith('+++ b/') else path
        elif header:
            continue
        elif path and path.endswith('.md') and Path(path).name != 'README.md':
            if line.startswith('+' + BREAKING_MARKER):
                net += 1
            elif line.startswith('-' + BREAKING_MARKER):
                net -= 1
    return net > 0


def release_type(declared, base_version, head_version):
    """`major` lets cargo-semver-checks accept a break; `minor` fails on one.

    Before 1.0 and during a prerelease of a new major version, such as
    1.0.0-beta.1, a declared break is admitted. A prerelease of a minor or
    patch release, such as 1.1.0-beta.1, is not: from a final 1.0, only a
    major bump admits a break.
    """
    base_major, head_major = (int(v.split('.')[0]) for v in (base_version, head_version))
    if head_major > base_major:
        return 'major'
    core, _, pre = head_version.partition('-')
    if head_major == 0 or (pre and core.split('.')[1:] == ['0', '0']):
        return 'major' if declared else 'minor'
    return 'minor'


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
    kind = release_type(declared, version(git('show', f'{base}:{VERSION_MANIFEST}')),
                        version((ROOT / VERSION_MANIFEST).read_text()))
    print(f'baseline {base}; declared breaking change: {declared}; release type {kind}', flush=True)
    command = ['cargo', 'semver-checks', 'check-release', '--baseline-rev', base,
               '--release-type', kind]
    for crate in STABLE_CRATES:
        command += ['--package', crate]
    return subprocess.call(command, cwd=ROOT)


if __name__ == '__main__':
    sys.exit(main())
