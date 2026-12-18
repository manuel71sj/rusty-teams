"""Generate a categorized changelog from git log since the previous GitHub release."""

import os
import re
import subprocess
import sys

FEAT_RE = re.compile(r"^feat(\([^)]+\))?!?: ")
FIX_RE = re.compile(r"^fix(\([^)]+\))?!?: ")


def run(*cmd: str) -> str:
    return subprocess.run(cmd, check=True, capture_output=True, text=True).stdout.strip()


def tag_exists(tag: str) -> bool:
    if not tag:
        return False
    res = subprocess.run(
        ["git", "rev-parse", "--verify", "--quiet", f"refs/tags/{tag}"],
        capture_output=True,
        text=True,
    )
    return res.returncode == 0


def find_previous_tag(current_tag: str) -> str:
    # Prefer the latest published GitHub release tag in this repository.
    if os.environ.get("GH_TOKEN"):
        try:
            out = run(
                "gh",
                "release",
                "list",
                "--limit",
                "5",
                "--json",
                "tagName",
                "--jq",
                ".[].tagName",
            )
            for candidate in out.splitlines():
                candidate = candidate.strip()
                if candidate and candidate != current_tag and tag_exists(candidate):
                    return candidate
        except subprocess.CalledProcessError:
            pass

    # Fallback: latest git tag reachable before HEAD.
    try:
        candidate = run("git", "describe", "--tags", "--abbrev=0", "HEAD^")
        if candidate and candidate != current_tag:
            return candidate
    except subprocess.CalledProcessError:
        pass

    return ""


def generate_changelog(current_tag: str) -> str:
    previous_tag = find_previous_tag(current_tag)
    rev_range = f"{previous_tag}..HEAD" if previous_tag else "HEAD"
    log_out = run("git", "log", "--no-merges", "--format=%h\t%s", rev_range)

    feats: list[str] = []
    fixes: list[str] = []
    others: list[str] = []

    for line in log_out.splitlines():
        if "\t" not in line:
            continue
        sha, subject = line.split("\t", 1)
        entry = f"- {subject} ({sha})"
        if FEAT_RE.match(subject):
            feats.append(entry)
        elif FIX_RE.match(subject):
            fixes.append(entry)
        else:
            others.append(entry)

    sections: list[str] = []
    if feats:
        sections.append("### Features\n\n" + "\n".join(feats))
    if fixes:
        sections.append("### Fixes\n\n" + "\n".join(fixes))
    if others:
        sections.append("### Other Changes\n\n" + "\n".join(others))

    if not sections:
        body = "No changes since the previous release."
    else:
        body = "## Changelog\n\n" + "\n\n".join(sections)

    repo = os.environ.get("GITHUB_REPOSITORY", "")
    if previous_tag and repo:
        body += f"\n\n**Full changelog**: https://github.com/{repo}/compare/{previous_tag}...{current_tag}"

    return body + "\n"


def main() -> int:
    if len(sys.argv) < 2:
        print("usage: main_changelog.py <tag>", file=sys.stderr)
        return 2
    sys.stdout.write(generate_changelog(sys.argv[1]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
