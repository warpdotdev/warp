#!/usr/bin/env python3
"""Validate a Factory file tree against warp-server.

Usage:
    python3 validate_factory_files.py [FACTORY_ROOT] [--json] [--server-root URL]
                                     [--factory-uid UID]

FACTORY_ROOT defaults to the current directory and must contain factory.yaml.

warp-server owns the Factory file format, so it is the only thing that decides
whether a tree is valid. This script collects the tree's resource files and
submits them to the validation endpoint, which runs the real parser plus the
state-independent checks the apply path would run next.

There is deliberately no local fallback. A bundled copy of the format is
routinely older than the server it is used against, and a stale copy does not
degrade gracefully: it reports confident, wrong diagnostics that invite an
agent to "repair" valid configuration by deleting it. Reporting that a tree
could not be checked is strictly safer than reporting the wrong answer, so when
the server cannot be reached this script says so and validates nothing.

The script selects resources by path and discovers explicit local blueprint
prompt-file references. The server alone interprets and validates the tree.

Use --factory-uid with WARP_API_KEY to validate shared component imports
against a registered Factory. This dry run does not replace apply-time checks
such as model, environment, secret, and provider alias resolution.

Exit codes:
    0  the server validated the tree and found no problem
    1  the server validated the tree and reported diagnostics
    2  the tree was not validated; the reason is printed
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import re
import sys
import unicodedata
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any, Optional

DEFAULT_SERVER_ROOT = "https://app.warp.dev"
VALIDATE_PATH = "/api/v1/factory-files/validate"
SCOPED_VALIDATE_PATH = "/api/v1/factory/{uid}/validate"
SHARED_COMPONENT_CHECK = "blueprint_availability"
WORKER_DIRECTORIES = ("agents", "workers")
RESOURCE_DIRECTORIES = (
    "agents",
    "automations",
    "benchmarks",
    "blueprints",
    "imports",
    "routers",
    "runners",
    "scorers",
    "webhooks",
    "workers",
)
SINGLETON_RESOURCES = {
    "factory.yaml": ("factory", ""),
    "blueprint.yaml": ("blueprint", ""),
    "router.yaml": ("router", "factory"),
    "self-improvement/agent.md": ("self_improvement", ""),
    "self-improvement/instructions.md": ("invalid", ""),
    "selfImprovement/instructions.md": ("self_improvement", ""),
}

# Bounded so an unreachable or slow server reports quickly rather than stalling
# an authoring session.
REQUEST_TIMEOUT_SECONDS = 10.0
MAX_RESPONSE_BYTES = 8 * 1024 * 1024

# Mirrors the caps the endpoint enforces, so an oversized tree is reported here
# rather than collecting a 400.
MAX_REMOTE_FILES = 2048
MAX_REMOTE_FILE_BYTES = 256 * 1024
MAX_REMOTE_CONTENT_BYTES = 2 * 1024 * 1024
MAX_ERROR_BYTES = 16 * 1024

_YAML_QUOTED = r"""(?:"(?:[^"\\]|\\.)*"|'(?:[^']|'')*')"""
_BLOCK_ENTRY = re.compile(rf"^ *(?P<key>{_YAML_QUOTED}|[^ \t:#][^:]*?):(?=\s|$)(?P<value>.*)$")
_FLOW_PROMPT = re.compile(
    rf"""^\{{\s*(?:file|"file"|'file')\s*:\s*({_YAML_QUOTED}|[^{{}},]+?)\s*,?\s*\}}$"""
)

SYMLINK_REFUSED = (
    "resource file is a symlink, or resolves outside the Factory root, and was not "
    "read. The server parses the repository tree, so it sees the link itself rather "
    "than its target and cannot accept this either. Replace it with a real file."
)

EXIT_VALID = 0
EXIT_DIAGNOSTICS = 1
EXIT_NOT_VALIDATED = 2


class NotValidated(Exception):
    """The tree was not checked. This is never a pass."""


class Problem:
    """One reported failure, located as precisely as the server allows."""

    def __init__(self, path: str, message: str, line: Optional[int] = None, pointer: str = ""):
        self.path = path
        self.message = message
        self.line = line
        self.pointer = pointer

    def as_dict(self) -> dict[str, Any]:
        return {
            "path": self.path,
            "line": self.line,
            "pointer": self.pointer,
            "message": self.message,
        }

    def render(self) -> str:
        location = self.path
        if self.line is not None:
            location += f":{self.line}"
        if self.pointer:
            return f"{location}: {self.pointer}: {self.message}"
        return f"{location}: {self.message}"


# ---------------------------------------------------------------------------
# Selecting the tree to submit
# ---------------------------------------------------------------------------


def classify(relative: str) -> tuple[str, str]:
    """Mirror the server's path classification. Returns (kind, name).

    The server owns the verdict, including whether names and contents are valid.
    """
    if relative in SINGLETON_RESOURCES:
        return SINGLETON_RESOURCES[relative]
    segments = relative.split("/")
    directory, base = segments[0], segments[-1]
    if len(segments) == 2 and directory == "imports" and _is_yaml(base):
        return "import", base.rsplit(".", 1)[0]
    if directory == "blueprints":
        if len(segments) == 3 and base == "blueprint.yaml":
            return "blueprint", segments[1]
        if len(segments) >= 4 and segments[2] == "stages" and base.endswith(".md"):
            return "blueprint_prompt", ""
    if len(segments) == 2 and segments[0] == "skills" and _is_yaml(segments[1]):
        return "skill_reference", ""
    if len(segments) >= 2 and segments[0] == "skills":
        return "skill", ""
    if (
        len(segments) == 4
        and directory in WORKER_DIRECTORIES
        and segments[2] == "skills"
        and _valid_name(segments[1])
        and _is_yaml(segments[3])
    ):
        return "skill_reference", segments[1]
    if len(segments) >= 4 and directory in WORKER_DIRECTORIES and segments[2] == "skills":
        return "skill", ""
    namespaced = len(segments) >= 3 and segments[1].startswith("@")
    if len(segments) == 3 or (len(segments) == 4 and namespaced):
        kind = {
            ("agents", "agent.md"): "agent",
            ("workers", "agent.md"): "agent",
            ("workers", "worker.md"): "agent",
            ("automations", "automation.md"): "automation",
            ("scorers", "scorer.md"): "scorer",
        }.get((directory, base))
        if kind:
            name = "/".join(segments[1:-1])
            if all(_valid_name(segment) for segment in segments[1:-1]):
                return kind, name
            return "invalid", ""
    if len(segments) == 2 and segments[0] == "automations" and segments[1].endswith(".md"):
        name = segments[1][: -len(".md")]
        return ("automation", name) if _valid_name(name) else ("invalid", "")
    if (
        directory in ("runners", "routers")
        and (len(segments) == 2 or (len(segments) == 3 and namespaced))
        and base.endswith(".yaml")
    ):
        slug = base[: -len(".yaml")]
        if not _valid_name(slug):
            return "invalid", ""
        return ("runner" if directory == "runners" else "router"), "/".join(
            (*segments[1:-1], slug)
        )
    if len(segments) == 2 and segments[0] == "scorers" and segments[1].endswith(".md"):
        return "invalid", ""
    if len(segments) == 3 and segments[0] == "benchmarks" and segments[2] == "suite.yaml":
        return ("benchmark_suite", segments[1]) if _valid_name(segments[1]) else ("invalid", "")
    if (
        len(segments) == 4
        and segments[0] == "benchmarks"
        and segments[2] == "tasks"
        and segments[3].endswith(".yaml")
    ):
        task_slug = segments[3][: -len(".yaml")]
        if _valid_name(segments[1]) and _valid_benchmark_task_slug(task_slug):
            return "benchmark_task", f"{segments[1]}/{task_slug}"
        return "invalid", ""
    if len(segments) == 2 and segments[0] == "webhooks" and segments[1].endswith(".yaml"):
        name = segments[1][: -len(".yaml")]
        return ("webhook", name) if _valid_name(name) else ("invalid", "")
    if directory in WORKER_DIRECTORIES and (
        base == "agent.md" or (directory == "workers" and base == "worker.md")
    ):
        return "invalid", ""
    if segments[0] == "automations" and base == "automation.md":
        return "invalid", ""
    if segments[0] == "runners" and base.endswith(".yaml"):
        return "invalid", ""
    if directory == "routers" and _is_yaml(base):
        return "invalid", ""
    if segments[0] == "scorers" and base == "scorer.md":
        return "invalid", ""
    if segments[0] == "benchmarks" and base.endswith((".yaml", ".yml")):
        return "invalid", ""
    if segments[0] == "webhooks" and _is_yaml(base):
        return "invalid", ""
    return "unrelated", ""


def _valid_name(name: str) -> bool:
    return name not in ("", ".", "..") and "/" not in name


def _is_yaml(name: str) -> bool:
    return name.endswith((".yaml", ".yml"))


def _direct_files(directory: Path) -> list[Path]:
    """Files directly inside directory, including symlinks so they can be refused."""
    with os.scandir(directory) as entries:
        return [
            Path(entry.path)
            for entry in entries
            if entry.is_symlink() or entry.is_file(follow_symlinks=False)
        ]


def _valid_benchmark_task_slug(slug: str) -> bool:
    if not slug or slug in (".", "..") or slug[0].isspace() or slug[-1].isspace():
        return False
    if any(
        character in '/\\<>:"|?*' or ord(character) < 0x20 or ord(character) == 0x7F
        for character in slug
    ):
        return False
    leading_segment = slug.split(".", 1)[0].upper()
    return leading_segment not in {"CON", "PRN", "AUX", "NUL"} and not (
        len(leading_segment) == 4
        and leading_segment[:3] in {"COM", "LPT"}
        and leading_segment[3] in "123456789"
    )


def _resource_files(root: Path) -> list[Path]:
    files = [
        root / relative
        for relative in SINGLETON_RESOURCES
        if (root / relative).is_symlink() or (root / relative).is_file()
    ]
    # Of a skills directory, only the reference files directly inside it are Factory format.
    if (root / "skills").is_dir():
        files.extend(_direct_files(root / "skills"))
    for directory_name in RESOURCE_DIRECTORIES:
        resource_root = root / directory_name
        if not resource_root.is_dir():
            continue
        for directory, child_directories, filenames in os.walk(resource_root):
            relative_directory = Path(directory).relative_to(root)
            parts = relative_directory.parts
            if directory_name in WORKER_DIRECTORIES and len(parts) == 2:
                child_directories[:] = [name for name in child_directories if name != "skills"]
                if (Path(directory) / "skills").is_dir():
                    files.extend(_direct_files(Path(directory) / "skills"))
            files.extend(Path(directory) / filename for filename in filenames)
    return sorted(files)


def _leaves_factory_root(path: Path, root: Path) -> bool:
    """Report whether reading path would follow a symlink or leave the tree.

    The server never resolves links: it parses an in-memory git tree, where a
    symlink is a blob whose content is the target path, so it sees the link
    itself. Following one here would both diverge from that and read a file the
    Factory does not contain - an untrusted repository could otherwise point a
    resource at any readable path and have its content uploaded.
    """
    try:
        relative = path.relative_to(root)
        current = root
        for segment in relative.parts:
            current /= segment
            if current.is_symlink():
                return True
        path.resolve().relative_to(root.resolve())
    except (OSError, ValueError, RuntimeError):
        return True
    return False


def _literal_string(text: str) -> str:
    if text.startswith("'") and text.endswith("'"):
        return text[1:-1].replace("''", "'")
    if text.startswith('"'):
        try:
            value = json.loads(text)
        except ValueError:
            return ""
        return value if isinstance(value, str) else ""
    if text.startswith(("'", "!", "&", "*", "{", "[", "|", ">", "#", "%", "@", "`")):
        return ""
    return text


def _entry_value(text: str) -> str:
    for token in re.finditer(rf"{_YAML_QUOTED}|(?<!\S)#.*", text):
        if token[0].startswith("#"):
            return text[:token.start()].strip()
    return text.strip()


def _local_prompt_paths(content: str) -> set[str]:
    """Find literal prompt references in block stages with block or inline prompt maps."""
    paths: set[str] = set()
    parents: list[tuple[int, str]] = []
    for line in content.lstrip("\ufeff").split("\n"):
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        indent = len(line) - len(line.lstrip(" "))
        while parents and parents[-1][0] >= indent:
            parents.pop()
        match = _BLOCK_ENTRY.match(line)
        role = "other"
        if match:
            key = _literal_string(match["key"].strip())
            value = _entry_value(match["value"])
            parent = parents[-1][1] if parents else "root"
            if parent == "root" and indent == 0 and key == "blueprint" and not value:
                role = "scope"
            elif parent in ("scope", "stage") and key == "stages" and not value:
                role = "stages"
            elif parent == "stages" and key and not value:
                role = "stage"
            elif parent == "stage" and key == "prompt":
                if not value:
                    role = "prompt"
                elif flow := _FLOW_PROMPT.fullmatch(value):
                    paths.add(_literal_string(flow[1]))
            elif parent == "prompt" and key == "file":
                paths.add(_literal_string(value))
        parents.append((indent, role))
    return paths


def _is_local_prompt_path(value: str) -> bool:
    if value != value.strip() or any(
        char in "\\:" or unicodedata.category(char) in ("Cc", "Cs") for char in value
    ):
        return False
    parts = value.split("/")
    if any(part.casefold() in ("", ".", "..", ".git") for part in parts):
        return False
    if os.name == "nt" and any(
        part.endswith((".", " ")) or Path(part).is_reserved() or any(c in '<>"|?*' for c in part)
        for part in parts
    ):
        return False
    return classify(value)[0] in ("unrelated", "skill")


def collect_tree(root: Path) -> tuple[list[dict[str, str]], list[Problem]]:
    """Collect the resource files to submit, refusing symlinks as the server does."""
    if not (root / "factory.yaml").is_file():
        raise NotValidated(f"{root} has no factory.yaml, so it is not a Factory root")
    files: list[dict[str, str]] = []
    problems: list[Problem] = []
    total = 0

    def collect(absolute: Path, relative: str) -> Optional[str]:
        nonlocal total
        if _leaves_factory_root(absolute, root):
            problems.append(Problem(relative, SYMLINK_REFUSED))
            return None
        try:
            if not absolute.is_file():
                return None
            with absolute.open("rb") as source:
                raw = source.read(MAX_REMOTE_FILE_BYTES + 1)
            if len(raw) > MAX_REMOTE_FILE_BYTES:
                raise NotValidated(f"{relative} is larger than the endpoint accepts")
            content = raw.decode("utf-8")
        except (OSError, UnicodeError) as error:
            problems.append(Problem(relative, f"could not read UTF-8 resource: {error}"))
            return None
        total += len(raw)
        if total > MAX_REMOTE_CONTENT_BYTES or len(files) >= MAX_REMOTE_FILES:
            raise NotValidated("the tree is larger than the endpoint accepts")
        files.append({"path": relative, "content": content})
        return content

    manifest = collect(root / "factory.yaml", "factory.yaml")
    for absolute in _resource_files(root):
        relative = absolute.relative_to(root).as_posix()
        if relative != "factory.yaml" and classify(relative)[0] not in ("unrelated", "skill"):
            collect(absolute, relative)
    if manifest is not None:
        for relative in sorted(_local_prompt_paths(manifest)):
            if _is_local_prompt_path(relative):
                collect(root / relative, relative)
    if not files:
        raise NotValidated("the tree has no resource files to submit")
    return files, problems


# ---------------------------------------------------------------------------
# Server-backed validation
# ---------------------------------------------------------------------------


class Outcome:
    """What the server found, and what it deliberately did not check."""

    def __init__(
        self,
        schema_version: str,
        problems: list[Problem],
        deferred: Optional[list[dict[str, Any]]] = None,
        shared_components_checked: bool = False,
        imports_without_factory_uid: bool = False,
    ):
        self.schema_version = schema_version
        self.problems = problems
        self.deferred = deferred or []
        self.shared_components_checked = shared_components_checked
        self.imports_without_factory_uid = imports_without_factory_uid

    def disclosure(self) -> str:
        """The sentence the agent must repeat. Never claim more than ran."""
        prefix = f"Validated with the warp-server parser for {self.schema_version}; "
        if self.imports_without_factory_uid:
            return (
                prefix
                + "state-dependent apply checks were not run. Warning: imported blueprints "
                "and staffing were not resolved. Use --factory-uid with WARP_API_KEY."
            )
        if self.shared_components_checked:
            return (
                prefix
                + "shared component checks ran, but other state-dependent apply checks were not run."
            )
        return prefix + "state-dependent apply checks were not run."


def server_root(argument: Optional[str]) -> str:
    """Resolve the server to ask, so a local or staging root needs no code change.

    WARP_SERVER_ROOT_URL is the name an Oz sandbox exports; without it here, a
    sandbox that never sets the older WARP_SERVER_ROOT silently validates
    against production instead of the server it actually belongs to.
    """
    chosen = (
        argument
        or os.environ.get("WARP_SERVER_ROOT")
        or os.environ.get("WARP_SERVER_ROOT_URL")
        or DEFAULT_SERVER_ROOT
    )
    return chosen.rstrip("/")


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    # urllib can forward Authorization when it follows a POST redirect as a GET.
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def _fetch(
    url: str, data: Optional[bytes], token: Optional[str], *, allow_redirects: bool = True
) -> bytes:
    """Send one request and return its raw body, letting errors propagate."""
    headers = {"Accept": "application/json"}
    if data is not None:
        headers["Content-Type"] = "application/json"
    if token:
        headers["Authorization"] = "Bearer " + token
    request = urllib.request.Request(url, data=data, headers=headers)
    open_url = (
        urllib.request.urlopen
        if allow_redirects
        else urllib.request.build_opener(_NoRedirect()).open
    )
    with open_url(request, timeout=REQUEST_TIMEOUT_SECONDS) as response:
        return response.read(MAX_RESPONSE_BYTES + 1)


def _forbidden_detail(error: urllib.error.HTTPError, token: Optional[str]) -> str:
    try:
        with error:
            raw = error.read(MAX_ERROR_BYTES + 1)
        if len(raw) > MAX_ERROR_BYTES:
            return ""
        payload = json.loads(raw)
    except (OSError, ValueError, RecursionError, http.client.HTTPException):
        return ""
    if not isinstance(payload, dict):
        return ""
    for key in ("detail", "message", "error", "title"):
        detail = payload.get(key)
        if isinstance(detail, str) and detail.strip():
            if token:
                detail = detail.replace(token, "[redacted]")
            printable = "".join(char if char.isprintable() else " " for char in detail)
            return " ".join(printable.split())[:500]
    return ""


def _request_json(
    url: str, token: Optional[str] = None, payload: Optional[Any] = None, *, scoped: bool = False
) -> Any:
    """Post or fetch JSON, turning every failure class into NotValidated.

    Only unscoped validation can recover from a stale token by retrying without it.
    """
    data = json.dumps(payload).encode("utf-8") if payload is not None else None
    try:
        body = _fetch(url, data, token, allow_redirects=not scoped)
    except urllib.error.HTTPError as error:
        if scoped and error.code == 401:
            error.close()
            raise NotValidated(
                "Factory-scoped validation rejected WARP_API_KEY (HTTP 401); "
                "check that the key is valid on the selected server"
            ) from error
        if scoped and error.code == 403:
            detail = _forbidden_detail(error, token)
            hint = f" Server detail: {detail}" if detail else ""
            raise NotValidated(
                "Factory-scoped validation was forbidden (HTTP 403). "
                "Read access alone is insufficient for new or unpinned external imports, "
                "which require source.plan permission." + hint
            ) from error
        if token and error.code in (401, 403):
            print(
                f"WARP_API_KEY was rejected with HTTP {error.code}; retrying without it, "
                "since this endpoint needs no credential.",
                file=sys.stderr,
            )
            try:
                body = _fetch(url, data, token=None)
            except urllib.error.HTTPError as retry_error:
                raise NotValidated(f"the server answered HTTP {retry_error.code}") from retry_error
            except Exception as retry_error:  # DNS, TLS, connection, timeout, proxy, ...
                raise NotValidated(
                    f"the server could not be reached: {retry_error}"
                ) from retry_error
        else:
            raise NotValidated(f"the server answered HTTP {error.code}") from error
    except Exception as error:  # DNS, TLS, connection, timeout, proxy, ...
        raise NotValidated(f"the server could not be reached: {error}") from error
    if len(body) > MAX_RESPONSE_BYTES:
        raise NotValidated("the server response was implausibly large")
    try:
        return json.loads(body.decode("utf-8"))
    except (UnicodeError, ValueError) as error:
        raise NotValidated(f"the server response was not JSON: {error}") from error


def validate(root: Path, base_url: str, factory_uid: Optional[str] = None) -> Outcome:
    """Submit the tree to the server, optionally in a registered Factory's scope."""
    scoped = factory_uid is not None
    token = os.environ.get("WARP_API_KEY")
    endpoint = VALIDATE_PATH
    if factory_uid is not None:
        if not re.fullmatch(r"[A-Za-z0-9_-]+", factory_uid):
            raise NotValidated("--factory-uid must be a Factory UID, not a URL or path")
        if not token or not token.strip():
            raise NotValidated("--factory-uid requires WARP_API_KEY")
        endpoint = SCOPED_VALIDATE_PATH.format(uid=factory_uid)
    files, problems = collect_tree(root)
    response = _request_json(base_url + endpoint, token=token, payload={"files": files}, scoped=scoped)
    if not isinstance(response, dict) or not isinstance(response.get("diagnostics"), list):
        raise NotValidated("the validation response was malformed")

    for diagnostic in response["diagnostics"]:
        if not isinstance(diagnostic, dict):
            raise NotValidated("the validation response was malformed")
        code = str(diagnostic.get("code", ""))
        message = str(diagnostic.get("message", ""))
        line = diagnostic.get("line")
        problems.append(
            Problem(
                str(diagnostic.get("path", "")),
                f"{code}: {message}" if code else message,
                line=line if isinstance(line, int) else None,
            )
        )
    deferred = [
        entry for entry in response.get("deferred_resolutions", []) if isinstance(entry, dict)
    ]
    reported = response.get("schema_version")
    checks_not_run = response.get("state_dependent_checks_not_run")
    shared_components_checked = (
        isinstance(checks_not_run, list)
        and all(isinstance(check, str) for check in checks_not_run)
        and SHARED_COMPONENT_CHECK not in checks_not_run
    )
    imports_without_factory_uid = not scoped and (
        any(classify(file["path"])[0] == "import" for file in files)
        or any(classify(problem.path)[0] == "import" for problem in problems)
    )
    return Outcome(
        reported if isinstance(reported, str) and reported else "unknown",
        problems,
        deferred,
        shared_components_checked=shared_components_checked,
        imports_without_factory_uid=imports_without_factory_uid,
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", nargs="?", default=".", help="Factory root containing factory.yaml")
    parser.add_argument("--json", action="store_true", help="emit machine-readable output")
    parser.add_argument(
        "--factory-uid",
        help="validate shared component imports against this registered Factory (requires WARP_API_KEY)",
    )
    parser.add_argument(
        "--server-root",
        default=None,
        help="warp-server root to validate against; defaults to $WARP_SERVER_ROOT, then "
        "$WARP_SERVER_ROOT_URL, then " + DEFAULT_SERVER_ROOT,
    )
    args = parser.parse_args()

    root = Path(args.root).resolve()
    try:
        outcome = validate(root, server_root(args.server_root), args.factory_uid)
    except NotValidated as reason:
        report = (
            f"This tree was NOT validated: {reason}. Nothing here says the files are "
            "correct or incorrect. Validate against a reachable warp-server, and say "
            "plainly that validation did not run."
        )
        if args.json:
            print(json.dumps({"validated": False, "reason": str(reason)}, indent=2))
        else:
            print(report, file=sys.stderr)
        return EXIT_NOT_VALIDATED

    problems = outcome.problems
    if args.json:
        print(
            json.dumps(
                {
                    "validated": True,
                    "valid": not problems,
                    "schema_version": outcome.schema_version,
                    "disclosure": outcome.disclosure(),
                    "problems": [problem.as_dict() for problem in problems],
                    "deferred_resolutions": outcome.deferred,
                },
                indent=2,
            )
        )
        return EXIT_DIAGNOSTICS if problems else EXIT_VALID

    if problems:
        print(f"{len(problems)} problem(s) in {root}:", file=sys.stderr)
        for problem in problems:
            print(f"  {problem.render()}", file=sys.stderr)
        print(outcome.disclosure(), file=sys.stderr)
        return EXIT_DIAGNOSTICS

    print(f"{root}: factory files are valid.")
    print(outcome.disclosure())
    for entry in outcome.deferred:
        print(
            f"  deferred: {entry.get('path', '')} {entry.get('field', '')} "
            f"({entry.get('kind', '')}) is resolved when the plan is applied"
        )
    return EXIT_VALID


if __name__ == "__main__":
    sys.exit(main())
