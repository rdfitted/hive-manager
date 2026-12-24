"""Light repo checks: leaked secrets, risky Python, risky workflow files.

Report mode: findings never fail the job. A scanner that breaks does, so a dead
scanner can't look like a clean result. Secret values and file names are never
printed. On a public repo only the counts are, because job logs there are public.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

MAX_ROWS = 100
NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0)  # Windows only: no console window on a local run.
BATCH = 50  # files per command, to stay under the operating system's limit
VERSIONS = 300  # most versions of one file to read back
BATCH_BYTES = 100_000_000
READ_BYTES = 1_000_000_000  # most old file content to read back in one scan
# Secrets that span lines: a key block, or a Kubernetes secret file.
SPANS_LINES = re.compile(rb"(?i)-----BEGIN|\bkind['\"]?\s*:\s*['\"]?secret\b")
EMPTY_TREE = "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
BUILT_IN = b"[extend]\nuseDefault = true\n"
ZERO = re.compile(r"^0+$")
# What Windows can't use in a file name: a:b is a drive or a hidden part of another file, and con.txt is a device.
NOT_ON_WINDOWS = re.compile(r'[<>:"\\|?*\x00-\x1f]|[. ]$|^(con|prn|aux|nul|conin\$|conout\$|(com|lpt)[0-9\u00b9\u00b2\u00b3])\s*(\.|$)', re.IGNORECASE)
LONG_NAME = re.compile(r"(?=[\w-]*\d)[\w-]{20,}")
# A workflow every working zizmor has something to say about.
KNOWN_BAD = """on: issue_comment
jobs:
  a:
    runs-on: ubuntu-latest
    steps:
      - run: echo "${{ github.event.comment.body }}"
"""


class ScanError(RuntimeError):
    pass


PROBLEMS = (ScanError, OSError, ValueError, KeyError, TypeError, IndexError, AttributeError, RecursionError)


def run(args: list[str], ok: tuple[int, ...] = (0,), cwd: Path | None = None, **env: str) -> bytes:
    """Run a command. Its output is never echoed: it could hold file content."""
    done = subprocess.run(args, check=False, capture_output=True, creationflags=NO_WINDOW, cwd=cwd, env={**os.environ, **env})
    if done.returncode not in ok:
        raise ScanError(f"{Path(args[0]).name} exited with code {done.returncode}")
    return done.stdout


def tool(name: str) -> str:
    """Full path of a scanner, because some of them run from another folder."""
    found = shutil.which(os.environ.get(f"{name.upper()}_BIN") or name)
    if not found:
        raise ScanError(f"{name} was not found")
    return os.path.abspath(found)


def tracked() -> list[str]:
    return names(run(["git", "ls-files", "-z"]))


def regular() -> set[str]:
    """Tracked files that are not links or submodules."""
    entries = names(run(["git", "ls-files", "-s", "-z"]))
    return {entry.split("\t", 1)[1] for entry in entries if entry.startswith("100")}


def names(raw: bytes) -> list[str]:
    return [os.fsdecode(name) for name in raw.split(b"\0") if name]


def changed_files(base: str, head: str) -> dict[str, str]:
    """Files present at head that differ from base, mapped to their name at base."""
    fields = names(run(["git", "diff", "--name-status", "-z", "-M", "--diff-filter=d", base, head]))
    result = {}
    while fields:
        status, old = fields.pop(0), fields.pop(0)
        result[fields.pop(0) if status[0] in "RC" else old] = old
    return result


def is_workflow(path: Path, name: str) -> bool:
    if name.startswith(".github/workflows/"):
        return name.endswith((".yml", ".yaml"))
    # Other tools use action.yml too. Only GitHub actions have a "runs" block.
    if path.name not in ("action.yml", "action.yaml"):
        return False
    lines = [line for line in re.sub(rb"(?m)^---\s*(?=\{)", b"", path.read_bytes()).splitlines() if line.strip() and not line.lstrip().startswith((b"#", b"---", b"%"))]
    if lines and lines[0].lstrip().startswith(b"{"):  # The whole file is one {a: b} block.
        return any(re.search(rb"\bruns['\"]?\s*:", line) for line in lines)
    indent = len(lines[0]) - len(lines[0].lstrip()) if lines else 0
    return any(re.match(rb" {%d}['\"]?runs['\"]?\s*:" % indent, line) for line in lines)


def kind(name: str) -> str:
    """Which code check a file name belongs to. Empty when none reads it."""
    if name.endswith(".py"):
        return "python"
    if name.startswith(".github/workflows/") and name.endswith((".yml", ".yaml")):
        return "workflow"
    return "action" if Path(name).name in ("action.yml", "action.yaml") else ""


def gitleaks(tmp: Path, config: Path | None, args: list[str], cwd: Path | None = None) -> list[dict]:
    report = tmp / "gitleaks.json"
    run([
        tool("gitleaks"), *args, "--redact=100", "--no-banner",
        "--ignore-gitleaks-allow", "--log-level=error", "--exit-code=0",
        "--report-format=json", f"--report-path={report}",
        *([f"--config={config}"] if config else []),
        # Ignore .gitattributes: marking a file binary would hide its lines from the log.
    ], cwd=cwd, GIT_ATTR_SOURCE=EMPTY_TREE)
    return json.loads(report.read_text(encoding="utf-8") or "[]") or []


def scan_history(tmp: Path, config: Path | None, revisions: str) -> list[dict]:
    """Scan every added line in history, so a secret that was added and then deleted is found too.

    A plain git log leaves out lines written while resolving a merge. --remerge-diff shows them.
    """
    # Gitleaks obeys a .gitleaksignore in the folder it scans or runs from, and a PR could add one. Git's own folder has none.
    folder = os.fsdecode(run(["git", "rev-parse", "--absolute-git-dir"])).removesuffix("\n")
    rows = gitleaks(tmp, config, ["git", folder, f"--log-opts=--remerge-diff {revisions}"], cwd=tmp)
    return [
        {"tool": "secret", "level": "high", "rule": r["RuleID"], "file": merged_path(r["File"], r.get("Commit") or "HEAD"),
         "line": r["StartLine"], "end": r["EndLine"], "commit": r.get("Commit") or "HEAD"}
        for r in rows
    ]


def edits(revisions: str) -> list[tuple[str, str, str, list[tuple[str, str]], str]]:
    """Every edit of an existing file, newest first.

    Gives the commit, name, new version, the name and version it replaced, and the file's name at head (empty if it is gone).
    """
    fields = iter(names(run(["git", "log", "--topo-order", "--remerge-diff", "--raw", "-z", "--no-abbrev", "-M", "--diff-filter=AMRTD", "--format=%H %P", *revisions.split()])))
    result, commit, parents = [], "", []
    now: dict[str, str] = {}  # Name at head of each file that was renamed or removed, as of the commit being read.
    earlier: dict[str, str] = {}  # The same for the commit before it.
    for field in fields:
        field = field.strip("\n").rsplit("\n", 1)[-1]  # Git can print a warning on the line before a commit.
        if not field.startswith(":"):
            commit, *parents = field.split(" ")
            now.update(earlier)
            earlier = {}
            continue
        _, mode, old, new, status = field.split(" ")
        before = next(fields)
        name = next(fields) if status[0] == "R" else before
        if status[0] in "AD":
            earlier[name] = ""  # Any older file with this name is another file.
            continue
        if status[0] == "R":
            earlier[before] = now.get(name, name)
            earlier.setdefault(name, "")
        if mode.startswith("100"):
            # What a merge starts from is never stored, so compare with each side instead.
            sides = [(before, old)] if len(parents) < 2 else [(path, parent) for parent in parents for path in {before: 0, name: 0}]
            result.append((commit, name, new, sides, now.get(name, name)))
    return result


def scan_replaced(tmp: Path, config: Path, revisions: str, everything: bool, history: list[dict], notes: list[str]) -> list[dict]:
    """Find a key swapped inside an old block and then removed again.

    History shows only added lines, so such a key has no header there, and the file at head no longer holds it.
    """
    current = {(name, blob) for name, blob in stored("HEAD")}
    todo: dict[str, list[tuple]] = {}
    count: Counter = Counter()
    unfit = 0
    for edit in edits(revisions):
        if not storable(edit[1]):
            unfit += 1
        elif (edit[1], edit[2]) not in current:  # Those are read whole anyway.
            count[edit[1]] += 1
            if count[edit[1]] <= VERSIONS:
                todo.setdefault(edit[2], []).append(edit)
    if unfit:
        notes.append(f"{unfit} old file version(s) were not read back, because this computer can't store a file with that name.")
    if skipped := sum(max(0, n - VERSIONS) for n in count.values()):
        notes.append(f"{skipped} old file version(s) were not read back, because one file changed more than {VERSIONS} times.")
    # Smallest first, so a few huge files can't use up the limit.
    total = left_out = 0
    # A version is scanned once under each name it had, so copies count too.
    for size, blob in sorted((size * len({edit[1] for edit in todo[blob]}), blob) for blob, size in sizes(list(todo)).items()):
        total += size
        if total > READ_BYTES:
            left_out += len(todo.pop(blob))
    if left_out:
        notes.append(f"{left_out} old file version(s) were not read back, because together they are too large.")
    shown: dict[tuple, list[dict]] = {}
    for row in history:
        shown.setdefault((row["commit"], row["file"]), []).append(row)
    kept: list[tuple] = []
    in_history: dict[int, set] = {}  # What the history scan already reported for each kept edit.
    found: dict[tuple[str, str], list[tuple[dict, tuple]]] = {}  # Findings of each file name and version.

    def read(wanted: dict[str, list[str]]) -> None:
        """Scan each version once per name, many at a time, because starting gitleaks is slow."""
        batch: list[tuple[tuple[str, str], bytes]] = []
        size = 0

        def flush() -> None:
            for (key, content), rows in zip(batch, scan_versions(tmp, config, [(key[0], text) for key, text in batch]), strict=True):
                found[key] = [(row, secret_part(row, content)) for row in rows]
            batch.clear()

        for blob, content in contents(list(wanted)):
            for name in wanted[blob]:
                if batch and size + len(content) > BATCH_BYTES:
                    flush()
                    size = 0
                batch.append(((name, blob), content))
                size += len(content)
        flush()

    # The full history can be long, so there only read files that hold a kind of secret that spans lines.
    chosen: dict[str, list[str]] = {}
    for blob, content in contents(list(todo)):
        if everything and not SPANS_LINES.search(content):
            continue
        for edit in todo[blob]:
            commit, name = edit[:2]
            in_history[len(kept)] = {secret_part(r, content) for r in shown.get((commit, as_printed(name)), [])}
            kept.append(edit)
            if name not in chosen.setdefault(blob, []):
                chosen[blob].append(name)
    read(chosen)

    before: dict[int, list[tuple[str, str]]] = {}
    earlier: dict[str, list[str]] = {}
    for i, (_, name, blob, old, _) in enumerate(kept):
        if found.get((name, blob)):
            # A merge's sides are commits, so look the file up there.
            before[i] = old if len(old) == 1 else [(n, b) for path, side in old for n, b in stored(side, path) if n == path]
            for path, version in before[i]:
                if storable(path) and (path, version) not in found and path not in earlier.setdefault(version, []):
                    earlier[version].append(path)
    read(earlier)

    order = {commit: i for i, commit in enumerate(os.fsdecode(run(["git", "log", "--topo-order", "--reverse", "--format=%H", *revisions.split()])).split())}
    seen: dict[str, set] = {}  # What older versions of each file held. Putting an old secret back doesn't make it new.
    result: list[dict] = []
    for i, sides in sorted(before.items(), key=lambda item: order[kept[item[0]][0]]):
        commit, name, blob, _, later = kept[i]
        known = seen.setdefault(name, set())
        known |= in_history[i] | {part for side in sides for _, part in found.get(side, [])}
        result.extend({**row, "commit": commit, "replaced": True, "later": as_printed(later)} for row, part in found[name, blob] if part not in known)
        known |= {part for _, part in found[name, blob]}
    return result


def secret_part(row: dict, content: bytes) -> tuple:
    """Like flagged, but for a Kubernetes secret only its data block. That rule also flags labels, and editing one doesn't make a new secret."""
    rule, lines = flagged(row, content)
    if rule != "kubernetes-secret-yaml":
        return rule, lines
    span = content.split(b"\n")[row["line"] - 1:row["end"]]
    # "data:" can come before or after "kind:". A label can have that name too, but is indented more.
    starts = [(len(start[1]), i) for i, line in enumerate(span) if (start := re.match(rb"(?i)([\s-]*)['\"]?data['\"]?\s*:", line))]
    if not starts:
        return rule, lines
    indent, first = min(starts)
    part = [span[first].strip()]
    for line in span[first + 1:]:
        if line.strip() and not line.lstrip().startswith((b"#", b"{{")):  # Comments and templates can start anywhere.
            if len(line) - len(line.lstrip()) <= indent:
                break
            part.append(line.strip())
    return rule, tuple(part) if len(part) > 1 else lines


def storable(name: str, windows: bool = os.name == "nt") -> bool:
    """Whether a name from history can be written below a folder. On Windows, D:/x would end up outside it."""
    parts = name.split("/")
    return not any(part in ("", ".", "..") or (windows and NOT_ON_WINDOWS.search(part)) for part in parts)


def scan_versions(tmp: Path, config: Path, versions: list[tuple[str, bytes]]) -> list[list[dict]]:
    """Scan each content under its own name, because an allowlist can depend on it. Gives the findings of each, in order."""
    root = tmp / "versions"
    shutil.rmtree(root, ignore_errors=True)
    folders: list[dict[str, int]] = []
    spelled: list[dict[str, str]] = []  # Windows and macOS treat Dir and dir as one folder, so keep those apart.
    for i, (name, content) in enumerate(versions):
        above = [folder.as_posix() for folder in Path(name).parents]
        n = 0
        while True:  # Versions of one file go in separate folders. A new folder always has room.
            if n == len(folders):
                folders.append({})
                spelled.append({})
            target = root / str(n) / name
            if as_printed(name) not in folders[n] and all(spelled[n].get(a.lower(), a) == a for a in above) and not target.is_dir():
                try:
                    target.parent.mkdir(parents=True, exist_ok=True)
                    with target.open("xb") as handle:
                        handle.write(content)
                    break
                except (FileExistsError, NotADirectoryError):
                    if not folders[n]:
                        raise
            n += 1
        folders[n][as_printed(name)] = i
        spelled[n].update((a.lower(), a) for a in above)
    found: list[list[dict]] = [[] for _ in versions]

    def scan(n: int) -> list[dict]:
        own = root / f"report{n}"
        own.mkdir()
        return scan_whole_files(own, config, root / str(n), list(folders[n]))

    # Starting gitleaks takes longer than reading a few files, so start several at once.
    with ThreadPoolExecutor(min(4, os.cpu_count() or 1)) as pool:
        for folder, rows in zip(folders, pool.map(scan, range(len(folders))), strict=True):
            for row in rows:
                found[folder[row["file"]]].append(row)
    return found


def as_printed(name: str) -> str:
    """Gitleaks swaps each byte that isn't valid UTF-8 for a replacement character."""
    return re.sub("[\udc80-\udcff]", "\ufffd", name)


def stored(commit: str, name: str = "") -> list[tuple[str, str]]:
    """Name and stored version of each regular file in a commit."""
    entries = names(run(["git", "--literal-pathspecs", "ls-tree", "-r", "-z", "--full-tree", commit, *(["--", name] if name else [])]))
    return [(entry.split("\t", 1)[1], entry.split()[2]) for entry in entries if entry.startswith("100")]


def sizes(blobs: list[str]) -> dict[str, int]:
    """Size of each stored file, without reading it. Ones that don't exist are left out."""
    with tempfile.TemporaryFile() as wanted:
        wanted.write("".join(f"{blob}\n" for blob in blobs).encode())
        wanted.seek(0)
        done = subprocess.run(["git", "cat-file", "--batch-check=%(objectname) %(objectsize)"], check=False, stdin=wanted, capture_output=True, creationflags=NO_WINDOW)
    if done.returncode:
        raise ScanError("git cat-file failed")
    rows = (line.split() for line in done.stdout.decode().splitlines())
    return {blob: int(size) for blob, size in rows if size != "missing"}


def contents(blobs: list[str]):
    """Each stored file's content, one at a time. Ones that don't exist, such as a submodule's, are left out."""
    with tempfile.TemporaryFile() as wanted:
        wanted.write("".join(f"{blob}\n" for blob in blobs).encode())
        wanted.seek(0)
        with subprocess.Popen(["git", "cat-file", "--batch"], stdin=wanted, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, creationflags=NO_WINDOW) as git:
            for blob in blobs:
                header = git.stdout.readline().split()
                if len(header) == 2:  # "missing"
                    continue
                if len(header) != 3:
                    raise ScanError("git cat-file stopped early")
                content = git.stdout.read(int(header[2]))
                if len(content) != int(header[2]) or git.stdout.read(1) != b"\n":
                    raise ScanError("git cat-file stopped early")
                if header[1] == b"blob":
                    yield blob, content


def scan_whole_files(tmp: Path, config: Path | None, where: Path, files: list[str]) -> list[dict]:
    """Scan whole files. History shows only added lines, so a key swapped inside an old block has no header there."""
    if not files:
        return []
    ignore = where / ".gitleaksignore"
    if ignore.is_file():  # Always a temporary copy. Gitleaks would obey it.
        ignore.unlink()
    return [
        {"tool": "secret", "level": "high", "rule": r["RuleID"], "file": Path(r["File"]).as_posix(), "line": r["StartLine"], "end": r["EndLine"]}
        for r in gitleaks(tmp, config, ["dir", "."], cwd=where)
    ]


def flagged(row: dict, content: bytes) -> tuple:
    """What a finding points at, so the same one found twice can be matched. Never printed."""
    if row["line"] < 1:  # The whole file is the finding, such as a .p12 key store.
        return row["rule"], hashlib.sha256(content).digest()
    # Gitleaks counts only \n as a line end. Python also counts a lone \r.
    lines = content.split(b"\n") if row["tool"] == "secret" else content.splitlines()
    return row["rule"], tuple(line.strip() for line in lines[row["line"] - 1:row["end"]])


def not_in_history(rows: list[dict], where: Path, history: list[dict]) -> list[dict]:
    """Drop what history already reported for the same file, or for one that is gone: it may have been renamed."""
    rules = {row["rule"] for row in rows}
    current = regular()
    shown: dict[str, bytes | None] = {}
    seen = set()
    for row in history:
        blob = f"{row['commit']}:{row['file']}"
        if row["rule"] in rules and blob not in shown:
            done = subprocess.run(["git", "show", blob], check=False, capture_output=True, creationflags=NO_WINDOW)
            shown[blob] = None if done.returncode else done.stdout
        if shown.get(blob) is None:
            continue
        # An old version of a file that is gone says nothing about another file with the same key, unless it was renamed to it.
        places = {row["file"]} & current
        if row.get("replaced"):
            places |= {row["later"]} & current
        elif not places:
            places = {""}
        seen.update((name, *flagged(row, shown[blob])) for name in places)

    def known(row: dict) -> bool:
        found = flagged(row, (where / row["file"]).read_bytes())
        return (row["file"], *found) in seen or ("", *found) in seen
    return [row for row in rows if not known(row)]


def merged_path(name: str, commit: str) -> str:
    """Gitleaks leaves git's "b/" on files that conflicted in a merge. Drop it unless that folder is real."""
    name = Path(name).as_posix()
    exists = ["git", "cat-file", "-e", f"{commit}:{name}"]
    if name.startswith("b/") and subprocess.run(exists, check=False, capture_output=True, creationflags=NO_WINDOW).returncode:
        return name[2:]
    return name


def gitleaks_config(tmp: Path, target: str, base: str, notes: list[str], failed: list[str]) -> Path:
    """The allowlist to use. A PR gets the target branch's current one, so it can't excuse its own secret."""
    if os.path.lexists(".gitleaksignore"):
        notes.append(".gitleaksignore is not used. Put exceptions in .gitleaks.toml.")
    config = Path(".gitleaks.toml")
    # A config without the built-in rules finds nothing and looks clean, so refuse it.
    # A link can point at a file that can't be read, so links are refused too.
    if os.path.lexists(config) and not (not config.is_symlink() and config.is_file() and keeps_rules(config.read_bytes())):
        problem = ".gitleaks.toml must be a file that sets useDefault = true under extend"
        if not target:
            raise ScanError(problem)
        failed.append(f"secrets: {problem}")  # The target branch's own settings still work, so scan with those.
    if not target:
        if config.exists():
            note_commits(config.read_bytes(), notes)
            return config.resolve()
        chosen = tmp / "gitleaks-built-in.toml"  # Always pass a file, or gitleaks would look for one in the folder it scans.
        chosen.write_bytes(BUILT_IN)
        return chosen
    if run(["git", "diff", "--name-only", base, "HEAD", "--", ".gitleaks.toml"]):
        notes.append("This PR changes .gitleaks.toml. The change takes effect after it merges.")
        if not failed and config.is_file() and not loads(tmp, config.resolve()):
            failed.append("secrets: gitleaks can't load this PR's .gitleaks.toml, so scans would fail after it merges")
    allowed = run(["git", "show", f"{target}:.gitleaks.toml"]) if run(["git", "ls-tree", target, ".gitleaks.toml"]) else b""
    if allowed and not keeps_rules(allowed):
        notes.append("The target branch's .gitleaks.toml turns the built-in rules off, so it was ignored.")
        allowed = b""
    # Always pass a file, or gitleaks would pick up the PR's own .gitleaks.toml.
    chosen = tmp / "gitleaks-target.toml"
    chosen.write_bytes(allowed or BUILT_IN)
    if allowed and not loads(tmp, chosen):  # Otherwise the PR that repairs it could not be scanned.
        notes.append("The target branch's .gitleaks.toml can't be loaded, so it was ignored.")
        chosen.write_bytes(BUILT_IN)
    note_commits(chosen.read_bytes(), notes)
    return chosen


def loads(tmp: Path, config: Path) -> bool:
    """Whether gitleaks accepts these settings. Valid TOML can still hold a pattern it refuses."""
    empty = tmp / "empty"
    empty.mkdir(exist_ok=True)
    try:
        gitleaks(tmp, config, ["dir", "."], cwd=empty)
    except ScanError:
        return False
    return True


def note_commits(raw: bytes, notes: list[str]) -> None:
    """Whole files have no commit to match, so a secret allowed by commit shows up again."""
    if "commits" in keys(tomllib.loads(raw.decode("utf-8"))):
        notes.append(".gitleaks.toml allows a secret by commit, which does not cover whole files or edited ones. Use paths or regexes instead.")


def keys(value: object) -> set[str]:
    """Every key at any depth, in lower case, because gitleaks ignores case."""
    if isinstance(value, dict):
        return {k.lower() for k in value}.union(*(keys(v) for v in value.values()))
    return set().union(*(keys(v) for v in value)) if isinstance(value, list) else set()


def keeps_rules(raw: bytes) -> bool:
    try:
        return tomllib.loads(raw.decode("utf-8")).get("extend", {}).get("useDefault") is True
    except (ValueError, AttributeError, RecursionError):
        return False


def scan_python(root: Path, files: list[str], notes: list[str]) -> list[dict]:
    files = [f for f in files if f.endswith(".py")]
    found, unread = [], 0
    for i in range(0, len(files), BATCH):
        batch = [f"./{f}" for f in files[i:i + BATCH]]
        # Bandit's default exclusions match ".git" anywhere, which would skip .github. Git already chose the files.
        command = [sys.executable, "-P", "-m", "bandit", "-q", "-f", "json", "-ll", "-x", "", *batch]
        report = json.loads(run(command, (0, 1), root))
        unread += len(report["errors"])
        found += [
            {"tool": "python", "level": r["issue_severity"].lower(), "rule": r["test_id"] + " " + r["test_name"],
             "file": Path(r["filename"]).as_posix().removeprefix("./"),
             "line": r["line_number"], "end": max(r["line_range"] or [r["line_number"]])}
            for r in report["results"]
        ]
    if unread:
        notes.append(f"{unread} Python file(s) could not be parsed and were not checked.")
    return found


def zizmor(root: Path, files: list[str]) -> list[dict]:
    raw = run([
        tool("zizmor"), "--offline", "--no-config", "--strict-collection", "--no-exit-codes", "--quiet",
        "--format=json-v1", *(f"./{f}" for f in files),
    ], cwd=root)
    found = []
    for item in json.loads(raw):
        level = item["determinations"]["severity"].lower()
        if item.get("ignored") or level not in ("medium", "high"):
            continue
        primary = [x for x in item["locations"] if x["symbolic"]["kind"] == "Primary"] or item["locations"]
        local = primary[0]["symbolic"]["key"]["Local"]
        span = primary[0]["concrete"]["location"]
        # The flagged lines can be a whole job or workflow, so any edit there would look new. The note names the exact permission.
        note = primary[0]["symbolic"]["annotation"] if item["ident"] == "excessive-permissions" else ""
        # The job it belongs to, so moving a permission to another job counts as new.
        route = [part.get("Key") for part in primary[0]["symbolic"]["route"]["route"]]
        found.append({
            "tool": "workflow", "level": level, "rule": item["ident"],
            "file": Path(local["verbatim_path"]).as_posix().removeprefix("./"),
            "line": span["start_point"]["row"] + 1, "end": span["end_point"]["row"] + 1,
            "note": note, "job": route[1] if note and route[:1] == ["jobs"] else "",
        })
    return found


def scan_workflows(root: Path, files: list[str], notes: list[str]) -> list[dict]:
    files = [f for f in files if is_workflow(root / f, f)]
    if not files:
        return []
    found, unread = [], 0
    for i in range(0, len(files), BATCH):
        batch = files[i:i + BATCH]
        try:
            found += zizmor(root, batch)
            continue
        except ScanError:
            check_zizmor_works()
        # One bad file fails the whole batch, so find out which ones can be read.
        for name in batch:
            try:
                found += zizmor(root, [name])
            except ScanError:
                unread += 1
    if unread:
        notes.append(f"{unread} workflow file(s) could not be parsed and were not checked.")
    return found


def check_zizmor_works() -> None:
    """Tell a bad file from a broken scanner, which must fail the job."""
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as folder:
        (Path(folder) / "known-bad.yml").write_text(KNOWN_BAD, encoding="utf-8")
        if not zizmor(Path(folder), ["known-bad.yml"]):
            raise ScanError("zizmor found nothing in a known bad workflow")


def drop_old(rows: list[dict], root: Path, base: str, changed: dict[str, str], tmp: Path, scan) -> list[dict]:
    """Drop findings the same file already had at base, unless they got worse.

    Matching is by rule and the flagged lines' text, or the job and permission for a permissions finding.
    """
    before = tmp / "base"
    shutil.rmtree(before, ignore_errors=True)
    before.mkdir()
    # Mode 100... is a regular file. Links and submodules have no content to compare.
    tree = names(run(["git", "ls-tree", "-r", "-z", base])) if rows else []
    existing = {entry.split("\t", 1)[1] for entry in tree if entry.startswith("100")}
    # Old copies keep their old name, because an allowlist can depend on it.
    renamed = {}
    for name in {r["file"] for r in rows}:
        # A renamed file only counts as old if its old name was checked too: ci.yml.disabled never ran.
        # Secrets are looked for in every file, whatever its name.
        if changed[name] in existing and storable(changed[name]) and (rows[0]["tool"] == "secret" or kind(changed[name]) == kind(name)):
            target = before / changed[name]
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(run(["git", "show", f"{base}:{changed[name]}"]))
            renamed[changed[name]] = name

    def key(row: dict, where: Path, name: str) -> tuple:
        content = (where / row["file"]).read_bytes()
        return (name, row["job"], row["rule"], row["note"]) if row.get("note") else (name, *flagged(row, content))

    known = Counter((key(r, before, renamed[r["file"]]), r["level"]) for r in scan(before, list(renamed), []) if r["file"] in renamed) if renamed else Counter()
    fresh = []
    for row in sorted(rows, key=lambda r: r["level"] != "high"):
        k = key(row, root, row["file"])
        # An old finding covers one that is as serious or less.
        match = next((level for level in dict.fromkeys((row["level"], "high")) if known[k, level]), None)
        if match:
            known[k, match] -= 1
        else:
            fresh.append(row)
    return fresh


def cell(value: object) -> str:
    """Strip anything that could act as markup."""
    return re.sub(r"[^\w ./@+=,:-]", "?", str(value), flags=re.ASCII)[:200]


def rule_cell(value: object) -> str:
    """Rule names come from the repo's own settings, so hide anything that looks like a key."""
    return cell(LONG_NAME.sub("long-name-hidden", str(value)))


def lookup(*args: str) -> list[str]:
    """Names git prints. Empty if git fails: a missing lookup number must not cost the report."""
    try:
        return names(run(["git", *args]))
    except (ScanError, OSError, ValueError):
        return []


def summary(rows: list[dict], scope: str, public: bool) -> str:
    labels = (("secret", "Leaked secrets"), ("python", "Risky Python"), ("workflow", "Risky workflow files"))
    out = ["## Repo scan (report only)", "", f"Scope: {scope}.", "", "| Check | Findings |", "|---|---|"]
    out += [f"| {label} | {sum(r['tool'] == tool for r in rows)} |" for tool, label in labels]
    if public and rows:
        out += ["", "This repo is public, so locations are not printed. Run the scan locally with REPO_PRIVATE=true to see them."]
    elif rows:
        out += ["", "| Check | Level | Rule | Where |", "|---|---|---|---|"]
        order = {"secret": 0, "workflow": 1, "python": 2}
        head = "".join(lookup("rev-parse", "HEAD")).strip()
        needed = {r["file"] for r in rows}
        trees: dict[str, dict[str, list[str]]] = {}
        for r in sorted(rows, key=lambda r: (order[r["tool"]], r["level"] != "high", r["file"], r["line"]))[:MAX_ROWS]:
            commit = r.get("commit") or head
            if commit not in trees:
                listing = lookup("ls-tree", "-r", "--full-tree", "--name-only", "-z", commit)
                # Gitleaks swaps each byte that isn't valid UTF-8 for a replacement character, so list those names that way too.
                # Two files can then share a name, so keep every number that fits.
                trees[commit] = {}
                for n, name in enumerate(listing, 1):
                    for shown in needed & {re.sub("[\udc80-\udcff]", "\ufffd", os.fsencode(name).decode("utf-8", "surrogateescape")), name}:
                        trees[commit].setdefault(shown, []).append(str(n))
            number = " or ".join(trees[commit].get(r["file"], ["unknown"]))
            where = f"file {number}, line {r['line']}" + (f" at {r['commit'][:8]}" if r.get("commit") else "")
            out.append(f"| {r['tool']} | {r['level']} | {(rule_cell if r['tool'] == 'secret' else cell)(r['rule'])} | {where} |")
        out += ["", ("File names are not printed, because a password can be part of one. To see file N, run "
                f"`git ls-tree -r --full-tree --name-only COMMIT | sed -n Np` with the commit in that row, or {head[:8] or 'the scanned commit'} if it has none.")]
        if len(rows) > MAX_ROWS:
            out += ["", f"{len(rows) - MAX_ROWS} more not shown."]
    out += ["", "A leaked secret must be revoked. Deleting the line is not enough.", ""]
    return "\n".join(out)


def main() -> int:
    base, head = os.environ.get("BASE_SHA", ""), os.environ.get("HEAD_SHA") or "HEAD"
    # Unknown visibility counts as public: print less, not more.
    public = os.environ.get("REPO_PRIVATE") != "true"
    pull_request = bool(base) and not ZERO.match(base)
    target = base if pull_request else ""
    rows: list[dict] = []
    failed: list[str] = []
    notes: list[str] = []

    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as folder:
        tmp = Path(folder)
        if pull_request:
            base = os.fsdecode(run(["git", "merge-base", base, head]).strip())
            changed = changed_files(base, head)
            revisions, scope, root = f"{base}..{head}", "what this PR adds", tmp / "head"
            root.mkdir()
        else:
            changed = {name: name for name in tracked()}
            revisions, scope, root = head, "this branch and its git history", Path.cwd()
        # Links can point outside the checkout, so they are not followed.
        files = [f for f in changed if not Path(f).is_symlink() and Path(f).is_file()]
        if pull_request:
            for name in files:
                (root / name).parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(name, root / name)

        def code(scan):
            def check(where: Path, some: list[str]) -> list[dict]:
                found = scan(where, some, notes)
                return drop_old(found, where, base, changed, tmp, scan) if pull_request else found
            return check

        def scan_secrets(where: Path, some: list[str]) -> list[dict]:
            config = gitleaks_config(tmp, target, base, notes, failed)
            history = scan_history(tmp, config, revisions)
            rows.extend(history)  # Now, so they still show if the rest fails.
            try:
                replaced = scan_replaced(tmp, config, revisions, not pull_request, history, notes)
            except PROBLEMS as error:  # The files as they are now still need their own check.
                replaced = []
                failed.append(f"secrets in old file versions: {error if isinstance(error, ScanError) else type(error).__name__}")
            rows.extend(replaced)
            history += replaced
            if not pull_request:
                # The checkout can hold files git doesn't track, so scan a copy of the tracked ones.
                where = tmp / "tracked"
                for name in some:
                    (where / name).parent.mkdir(parents=True, exist_ok=True)
                    shutil.copyfile(name, where / name)

            def whole(folder: Path, names: list[str], _notes: list[str]) -> list[dict]:
                return scan_whole_files(tmp, config, folder, names)
            # Gitleaks changes names that aren't valid UTF-8. Those can't be compared, so they always show.
            garbled = any("\ud800" <= char <= "\udfff" for name in tracked() for char in name)
            unnamed, found = [], []
            for row in whole(where, some, notes):
                (found if row["file"] in changed and not (garbled and "\ufffd" in row["file"]) else unnamed).append(row)
            if pull_request:
                found = drop_old(found, where, base, changed, tmp, whole)
            return unnamed + not_in_history(found, where, history)

        checks = (("secrets", scan_secrets), ("python", code(scan_python)), ("workflows", code(scan_workflows)))
        for name, check in checks:
            try:
                rows += check(root, files)
            except PROBLEMS as error:
                failed.append(f"{name}: {error if isinstance(error, ScanError) else type(error).__name__}")

    text = summary(rows, scope, public)
    text += "".join(f"\nNote: {note}\n" for note in notes)
    if failed:
        text += "\n**Scanner failed, so this result is incomplete:** " + cell("; ".join(failed)) + "\n"
    print(text)
    if target := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(target, "a", encoding="utf-8") as handle:
            handle.write(text)
    if rows:
        print(f"::warning title=Repo scan::{len(rows)} finding(s). See the job summary.")
    return 1 if failed else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except PROBLEMS as error:  # A traceback could print a file name.
        sys.exit(f"Repo scan failed: {error if isinstance(error, ScanError) else type(error).__name__}")
