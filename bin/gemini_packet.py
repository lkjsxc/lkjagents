"""Bounded advisory packets from Git objects, not worker state or worktree edits.

Name-based call discovery is deliberately advisory: it does not resolve overloads,
dynamic dispatch, aliases, macros or every multiline signature.
"""
import ast
from collections import Counter, defaultdict
from dataclasses import dataclass
import json
import os
from pathlib import PurePosixPath
import re
import subprocess


PACKET_BYTES = 25_000
QUESTION_BYTES = 6_144
OMITTED_BYTES = 1_800
SOURCE_GLOBS = ("*.lkj", "*.rs", "*.py", "*.ts", "*.tsx", "*.js", "*.jsx")
RUST = re.compile(r"^\s*(?:(?:pub(?:\([^)]*\))?|async|const|unsafe|extern|default)\s+)*fn\s+(\w+)")
PYTHON = re.compile(r"^\s*(?:async\s+)?def\s+(\w+)\s*\(")
JS = re.compile(
    r"^\s*(?:(?:export|default|declare|async|public|private|protected|static|override|readonly)\s+)*"
    r"(?:function\s*\*?\s*(\w+)|(?:const|let|var)\s+(\w+)\s*=\s*(?:async\s+)?"
    r"(?:\([^)]*\)|\w+)\s*(?::[^=]+)?=>|(\w+)\s*(?:<[^>]*>)?\([^)]*\)\s*(?::[^={]+)?\s*\{)"
)
CALL = re.compile(r"\b([A-Za-z_]\w*)\s*(?:(?:::)?<[^<>\n]*>\s*)?\(")
NON_CALLS = frozenset("if else while for match switch catch with return typeof sizeof assert fn def function super".split())
RUST_EXPORT = re.compile(r"^\s*pub(?:\([^)]*\))?\s+(?:(?:unsafe|async)\s+)*(struct|enum|trait|type|const|static|mod|union|use)\b\s*(?:mut\s+)?(\w+)?")
JS_EXPORT = re.compile(r"^\s*export\s+(?:(?:default|declare|abstract|async)\s+)*(class|interface|type|enum|const|let|var|function)\s+(\w+)")
RUST_ITEM = re.compile(r"^\s*(?:(?:pub(?:\([^)]*\))?|unsafe|async|default)\s+)*"
                       r"((?:impl|trait|struct|enum|union|type|const|static|mod|use)\b|macro_rules!)\s*(\w+)?")
JS_ITEM = re.compile(r"^\s*(?:(?:export|default|declare|abstract|async)\s+)*"
                     r"(class|interface|type|enum|const|let|var|import)\b\s*(\w+)?")
HUNK = re.compile(r"^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@")
# Replace literals/comments with spaces while keeping source line numbers and columns.
LEXICAL = re.compile(r'''/\*.*?\*/|//[^\n]*|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\\n])*'|`(?:\\.|[^`\\])*`''', re.S)
RUST_LEXICAL = re.compile(r"""r(?P<hashes>#{0,255})".*?"(?P=hashes)|/\*.*?\*/|//[^\n]*|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\\n])'""", re.S)
PY_LEXICAL = re.compile(r"""\#([^\n]*)|'''[\s\S]*?'''|""" + '"""[\\s\\S]*?"""' + r'''|"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*' '''.rstrip())


def byte_len(text):
    return len(text.encode("utf-8"))


def path_label(path):
    # Git paths may contain control characters or undecodable bytes.
    return json.dumps(path, ensure_ascii=True)


def operational(path):
    parts = PurePosixPath(path.lower()).parts
    return (any(part in {"prompts", "briefs", ".crew", ".crew-progress.md"} for part in parts)
            or (PurePosixPath(path).suffix.lower() in {".md", ".txt", ".json", ".yaml", ".yml"}
                and re.search(r"(?:^|[-_.])(?:prompt|brief)(?:[-_.]|$)", parts[-1]) is not None))


def priority(path):
    p = PurePosixPath(path.lower())
    if (set(p.parts) & {"generated", "dist", "target", "node_modules", "vendor"}
            or p.name.endswith((".lock", ".min.js", ".generated.ts", ".gen.rs"))
            or p.name in {"package-lock.json", "pnpm-lock.yaml"}):
        return 5
    if (set(p.parts) & {"test", "tests", "fixtures", "__tests__", "spec", "witness", "semantic_tests", "bench"}
            or p.name.startswith(("test_", "test-")) or p.stem in {"test", "tests", "spec"}
            or p.name == "check.sh" or re.search(r"[._-](?:tests?|spec)\.", p.name)):
        return 4
    if p.suffix in {".md", ".rst", ".txt"} or "docs" in p.parts:
        return 3
    return 0


def source_text(raw):
    # The brief transport requires LF text without NUL.
    return raw.decode("utf-8", errors="replace").replace("\r\n", "\n").replace("\r", "\\r").replace("\0", "\\0")


@dataclass(frozen=True)
class Function:
    name: str
    start: int
    end: int
    signature: str = ""
    exported: bool = False
    decl: int = 0


class Source:
    def __init__(self, path, raw):
        self.lines = source_text(raw).split("\n")
        if self.lines[-1] == "":
            self.lines.pop()
        python = path.endswith(".py")
        pattern = PYTHON if python else RUST if path.endswith((".rs", ".lkj")) else JS
        lexical = PY_LEXICAL if python else RUST_LEXICAL if pattern is RUST else LEXICAL
        self.code = lexical.sub(lambda m: re.sub(r"[^\n]", " ", m[0]), "\n".join(self.lines)).split("\n")
        self.functions = []
        self.exports = []
        self.python_items = None
        self.rust = pattern is RUST
        if python:
            try:
                tree = ast.parse("\n".join(self.lines))
            except (SyntaxError, ValueError, RecursionError):
                pass
            else:
                self.python_items = [Function(getattr(node, "name", type(node).__name__),
                                              min([node.lineno] + [d.lineno for d in getattr(node, "decorator_list", ())]),
                                              node.end_lineno)
                                     for node in tree.body]
                self.functions = sorted(
                    (Function(node.name, min([node.lineno] + [d.lineno for d in node.decorator_list]),
                              node.end_lineno, decl=node.lineno) for node in ast.walk(tree)
                     if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef))),
                    key=lambda fn: fn.start)
                return
        for i, line in enumerate(self.code):
            match = pattern.match(line)
            if not match:
                continue
            name = next(group for group in match.groups() if group is not None)
            if name in NON_CALLS:
                continue
            if python:
                indent = len(line) - len(line.lstrip())
                end = i + 1
                # Start after a possibly multiline signature.
                while end < len(self.code) and not self.code[end - 1].rstrip().endswith(":"):
                    end += 1
                while end < len(self.code) and (not self.code[end].strip()
                        or len(self.code[end]) - len(self.code[end].lstrip()) > indent):
                    end += 1
            elif pattern is JS and "=>" in line and "{" not in line.split("=>", 1)[1]:
                end = i + 1
                signature = self.lines[i].strip()
                exported = line.lstrip().startswith("export ")
                self.functions.append(Function(name, i + 1, end, signature, exported))
                continue
            else:
                end, signature = self.braced_span(i, rust=pattern is RUST)
                exported = (line.lstrip().startswith(("pub ", "pub(")) if pattern is RUST
                            else line.lstrip().startswith("export "))
                start = i
                if pattern is RUST:
                    # A cfg/test attribute changes the contract of the body it guards.
                    while start and self.code[start - 1].lstrip().startswith("#["):
                        start -= 1
                self.functions.append(Function(name, start + 1, end, signature, exported, i + 1))
                continue
            self.functions.append(Function(name, i + 1, max(i + 1, end)))

        self.exports = [fn for fn in self.functions if fn.exported]
        export_pattern = RUST_EXPORT if pattern is RUST else JS_EXPORT if pattern is JS else None
        if export_pattern:
            for i, line in enumerate(self.code):
                match = export_pattern.match(line)
                if not match or any((fn.decl or fn.start) == i + 1 for fn in self.exports):
                    continue
                kind, name = match.groups()
                if kind == "const" and name == "fn":
                    continue
                end, signature = self.braced_span(
                    i, rust=pattern is RUST,
                    statement=pattern is RUST and kind in {"type", "const", "static", "use"})
                self.exports.append(Function(name or kind, i + 1, end, signature, True))
        if pattern is JS:
            for i, line in enumerate(self.code):
                if re.match(r"^\s*export\s+(?:\{|\*)", line):
                    end, signature = self.braced_span(i, rust=False, statement=True)
                    self.exports.append(Function("re-export", i + 1, end, signature, True))

    def braced_span(self, i, *, rust, statement=False):
        """Lexical body boundary, ignoring delimiters nested in a signature.
        Not a language parser; complex declarations can require an explicit pin.
        """
        parens = brackets = angles = depth = 0
        signature = None
        for j in range(i, len(self.code)):
            line = self.code[j]
            if j > i and signature is None and not (parens or brackets or angles or depth) and (
                    (RUST if rust else JS).match(line) or
                    (RUST_EXPORT if rust else JS_EXPORT).match(line)):
                return j, "\n".join(self.lines[i:j]).strip()
            for k, char in enumerate(line):
                if depth:
                    if char == "{":
                        depth += 1
                    elif char == "}":
                        depth -= 1
                        if depth == 0 and not statement:
                            return j + 1, signature
                    continue
                if char == "(":
                    parens += 1
                elif char == ")":
                    parens -= 1
                elif char == "[":
                    brackets += 1
                elif char == "]":
                    brackets -= 1
                elif rust and not statement and char == "<":
                    angles += 1
                elif rust and not statement and char == ">" and angles and (k == 0 or line[k - 1] != "-"):
                    angles -= 1
                elif not (parens or brackets or angles):
                    if char == "{":
                        if not statement:
                            signature = "\n".join(self.lines[i:j] + [self.lines[j][:k]]).strip()
                        depth = 1
                    elif char == ";":
                        return j + 1, "\n".join(self.lines[i:j] + [self.lines[j][:k + 1]]).strip()
            if statement and not rust and not (parens or brackets or depth) and (
                    "from" in line or line.rstrip().endswith("}")):
                return j + 1, "\n".join(self.lines[i:j + 1]).strip()
        return len(self.lines), signature or "\n".join(self.lines[i:]).strip()

    def new_items(self):
        """Partition new source into complete recognized spans and intervening context.

        A multi-method impl is too coarse a budget unit: keep its declaration
        and non-method lines as context and each direct method as a named unit.
        Do not separate a nested function from its containing function/block.
        Unrecognized regions stay whole rather than guessing a line cutoff.
        """
        if self.python_items is not None:
            return self.with_context(self.python_items, 1, len(self.lines))

        # Only recognize declarations at the lexical outer level. The same
        # depth check identifies direct methods of an impl, not local functions.
        depths = []
        depth = 0
        for line in self.code:
            depths.append(depth)
            depth += sum(line.count(c) for c in "{([") - sum(line.count(c) for c in "})]")
        def attribute_start(line):
            # Include adjacent multiline Rust attributes as well as the simple
            # attribute lines already included in the function index.
            start = line
            if self.rust:
                while start and self.code[start - 1].rstrip().endswith("]"):
                    previous = start - 1
                    while previous and depths[previous] != depths[line]:
                        previous -= 1
                    if depths[previous] != depths[line] or not self.code[previous].lstrip().startswith("#["):
                        break
                    start = previous
            return start

        functions = {fn.decl or fn.start: fn for fn in self.functions}
        pattern = RUST_ITEM if self.rust else JS_ITEM
        items = []
        i = 0
        while i < len(self.lines):
            if depths[i] != 0:
                i += 1
                continue
            fn = functions.get(i + 1)
            if fn:
                # A JS arrow with an expression body can continue on later
                # lines; take the statement span rather than the call index's
                # single-line heuristic.
                if not self.rust and re.match(r"^\s*(?:export\s+)?(?:const|let|var)\b", self.code[i]):
                    end, _ = self.braced_span(i, rust=False, statement=True)
                    fn = Function(fn.name, fn.start, max(fn.end, end), exported=fn.exported)
                items.append(Function(fn.name, min(fn.start, attribute_start(i) + 1), fn.end,
                                      exported=fn.exported))
                i = fn.end
                continue
            match = pattern.match(self.code[i])
            if not match:
                i += 1
                continue
            kind, name = match.groups()
            statement = kind in {"type", "const", "static", "use", "let", "var", "import"}
            end, signature = self.braced_span(i, rust=self.rust, statement=statement)
            # Keep preceding Rust attributes with their declaration, as for fn.
            start = attribute_start(i)
            exported = self.code[i].lstrip().startswith(("pub ", "pub(", "export "))
            label = f"{kind} {name}" if name else kind
            if kind == "impl":
                label = " ".join(signature.split())
                methods = [method for method in self.functions
                           if i + 1 < (method.decl or method.start) <= method.end < end
                           and depths[(method.decl or method.start) - 1] == 1]
                if len(methods) > 1:
                    # Keep the owner in the heading even when its opening
                    # context could not fit. Methods retain exact REF bytes.
                    members = [Function(f"{label}::{method.name}",
                                        min(method.start, attribute_start((method.decl or method.start) - 1) + 1),
                                        method.end, exported=method.exported) for method in methods]
                    items.extend(self.with_context(members, start + 1, end, label + " context"))
                else:
                    if methods:
                        label += f"::{methods[0].name}"
                        exported = exported or methods[0].exported
                    items.append(Function(label, start + 1, end, exported=exported))
            else:
                items.append(Function(label, start + 1, end, exported=exported))
            i = end
        return self.with_context(items, 1, len(self.lines))

    def with_context(self, items, start, end, label="file context"):
        """Retain nonempty gaps as indivisible ranges, with no overlap or clipping."""
        result = []
        for item in items:
            if item.start < start:
                # Two declarations on one source line cannot be split safely.
                # Preserve their union as one piece instead.
                previous = result.pop()
                item = Function(previous.name + "; " + item.name, previous.start,
                                max(previous.end, item.end), exported=previous.exported or item.exported)
            elif item.start > start and any(line.strip() for line in self.lines[start - 1:item.start - 1]):
                result.append(Function(label, start, item.start - 1))
            result.append(item)
            start = item.end + 1
        if start <= end and any(line.strip() for line in self.lines[start - 1:end]):
            result.append(Function(label, start, end))
        return result

    def enclosing(self, line):
        return next((fn for fn in reversed(self.functions) if fn.start <= line <= fn.end), None)

    def calls(self, fn):
        return set(CALL.findall("\n".join(self.code[fn.start - 1:fn.end]))) - NON_CALLS - {fn.name}


class Repo:
    def __init__(self):
        self.root = subprocess.check_output(["git", "rev-parse", "--show-toplevel"]).decode().rstrip("\n")
        self.sources = {}

    def git(self, *args, missing_ok=False):
        proc = subprocess.run(["git", "-C", self.root, *args], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        if proc.returncode and not (missing_ok and proc.returncode == 1):
            raise ValueError(source_text(proc.stderr).strip() or "git command failed")
        return proc.stdout

    def commit(self, ref):
        return self.git("rev-parse", "--verify", "--end-of-options", ref + "^{commit}").decode().strip()

    def source(self, ref, path):
        key = (ref, path)
        if key not in self.sources:
            self.sources[key] = Source(path, self.git("show", ref + ":" + path))
        return self.sources[key]

    def grep(self, ref, names):
        # Batch names to bound the argument size; one hit may match several names.
        names = sorted(names)
        for i in range(0, len(names), 128):
            pattern = "|".join(names[i:i + 128])
            raw = self.git("grep", "-n", "-z", "-I", "-E", "-w", "-e", pattern, ref, "--",
                           *SOURCE_GLOBS, missing_ok=True)
            for match in re.finditer(rb"([^\0]+)\0(\d+)\0[^\n]*\n", raw):
                path = os.fsdecode(match[1].split(b":", 1)[1])
                if not operational(path):
                    yield path, int(match[2])


@dataclass(frozen=True)
class Piece:
    rank: tuple
    path: str
    text: str
    kind: str
    label: str = ""
    span: tuple = ()
    primary: bool = False


def hunks(diff):
    starts = list(re.finditer(r"^@@ -\d+[^\n]*\n", diff, flags=re.M))
    for i, match in enumerate(starts):
        yield diff[match.start():starts[i + 1].start() if i + 1 < len(starts) else len(diff)]


def changed_spans(hunk, before, after):
    """Identify actual affected declarations by source coordinate, not name.
    A deletion within a surviving function also identifies its REF body.
    """
    match = HUNK.match(hunk)
    old, new = map(int, match.groups())
    old_functions, new_functions, old_exports, new_exports = set(), set(), set(), set()

    def at(source, line, functions, exports):
        if source:
            fn = source.enclosing(line)
            if fn:
                functions.add(fn)
            exports.update(item for item in source.exports if item.start <= line <= item.end)

    for line in hunk.split("\n")[1:]:
        if line.startswith("-") and before:
            at(before, old, old_functions, old_exports)
            # The new cursor is adjacent to the deletion. Only match a surviving
            # declaration of the same name at this position, not distant overloads.
            if after:
                fn = before.enclosing(old)
                for pos in (new, new - 1):
                    candidate = after.enclosing(pos)
                    if fn and candidate and candidate.name == fn.name:
                        new_functions.add(candidate)
                        break
                for item in before.exports:
                    if item.start <= old <= item.end:
                        new_exports.update(candidate for candidate in after.exports
                                           if candidate.name == item.name
                                           and candidate.start <= new <= candidate.end + 1)
        if line.startswith("+"):
            at(after, new, new_functions, new_exports)
        if line.startswith((" ", "-")):
            old += 1
        if line.startswith((" ", "+")):
            new += 1
    return old_functions, new_functions, old_exports, new_exports


def fenced(code, language="text"):
    # Git content can itself contain Markdown fences.
    fence = "`" * max(3, 1 + max((len(m[0]) for m in re.finditer(r"`+", code)), default=0))
    return f"{fence}{language}\n{code.rstrip(chr(10))}\n{fence}\n"


def excerpt(source, start, end):
    return "\n".join(f"{n}: {source.lines[n - 1]}" for n in range(start, end + 1))


def pin_material(repo, ref, files):
    pins = []
    for i, spec in enumerate(files):
        match = re.fullmatch(r"(.+):(\d+)-(\d+)", spec)
        path = match[1] if match else spec
        if (not path or path.startswith("/") or any(part in {"", ".", ".."} for part in path.split("/"))
                or "\0" in path or operational(path)):
            raise ValueError(f"invalid or excluded --file path: {path_label(path)}")
        try:
            entry = repo.git("--literal-pathspecs", "ls-tree", "-z", ref, "--", path)
            if not entry.startswith((b"100644 blob ", b"100755 blob ")):
                raise ValueError("not a regular tracked file")
            raw = repo.git("show", ref + ":" + path)
            if b"\0" in raw:
                raise ValueError("binary file")
            raw.decode("utf-8")
        except (ValueError, UnicodeError) as exc:
            raise ValueError(f"--file {path_label(path)} is not a readable UTF-8 file at REF: {exc}") from exc
        source = Source(path, raw)
        if not source.lines and not match:
            pins.append(Piece((-1, i), path, f"\n### Pinned REF {path_label(path)}\n\nEmpty file at REF.\n", "pin"))
            continue
        start, end = (int(match[2]), int(match[3])) if match else (1, len(source.lines))
        if not 1 <= start <= end <= len(source.lines):
            raise ValueError(f"--file {path_label(path)} range {start}-{end} is outside 1-{len(source.lines)}")
        label = f"{start}-{end}"
        pins.append(Piece((-1, i), path, f"\n### Pinned REF {path_label(path)}:{label}\n\n"
                          + fenced(excerpt(source, start, end)), "pin", label))
    return pins


def material(repo, base, ref):
    pieces = []
    omitted = Counter()
    changed = defaultdict(set)
    raw = repo.git("diff", "--name-only", "--no-renames", "-z", base, ref, "--")
    changed_paths = list(map(os.fsdecode, filter(None, raw.split(b"\0"))))
    for path in changed_paths:
        if operational(path):
            omitted[("excluded operational path", path, "")] += 1
            continue
        diff = source_text(repo.git("--literal-pathspecs", "diff", "--no-renames", "--no-color",
                                    "--no-ext-diff", "--no-textconv", "--unified=1", base, ref, "--", path))
        file_hunks = list(hunks(diff))
        if not file_hunks:
            omitted[("binary/metadata-only change", path, "")] += 1
            continue
        is_source = any(path.endswith(glob[1:]) for glob in SOURCE_GLOBS)
        added = "\n--- /dev/null\n" in diff
        before = repo.source(base, path) if is_source and not added else None
        after = repo.source(ref, path) if is_source and "\n+++ /dev/null\n" not in diff else None
        rank = priority(path)
        new_test = added and rank == 4
        # Source and existing-test changes are first. New test diffs are a
        # separate tier; prose/generated changes cannot crowd out code evidence.
        tier = 2 if new_test else 4 if rank in (3, 5) else 0
        if added and after and tier == 0:
            # A new file has no BASE body or modified-function supplement.
            # Partition its REF evidence once, rather than generating a giant
            # diff and duplicating it in lower-priority full-body candidates.
            changed[path].update(after.functions)
            for item in after.new_items():
                label = f"{item.name} {item.start}-{item.end}"
                pieces.append(Piece((0, rank, False, path, item.start), path,
                                    f"\n### New REF item {path_label(path)}:{item.start}-{item.end} ({item.name})\n\n"
                                    + fenced("\n".join(after.lines[item.start - 1:item.end])),
                                    "new source item", label, (item.start, item.end), item.exported))
            continue
        old_exports, new_exports = set(), set()
        for i, hunk in enumerate(file_hunks):
            old_fns, new_fns, old_items, new_items = changed_spans(hunk, before, after)
            changed[path].update(new_fns)
            old_exports.update(old_items)
            new_exports.update(new_items)
            names = {fn.name for fn in old_fns | new_fns}
            context = " — " + ", ".join(sorted(names)) if names else ""
            kind = "new test diff" if new_test else "diff hunk"
            title = "New test diff" if new_test else "Diff"
            # Test drivers precede their fixture inputs within the new-test tier.
            fixture = bool(set(PurePosixPath(path).parts) & {"fixtures", "fixture"})
            new_start = int(HUNK.match(hunk)[2])
            new_count = sum(line.startswith((" ", "+")) for line in hunk.split("\n")[1:])
            pieces.append(Piece((tier, rank, fixture, path, i), path,
                                f"\n### {title} {path_label(path)}{context}\n\n" + fenced(hunk, "diff"),
                                kind, hunk.split("\n", 1)[0].split(" @@")[0] + " @@",
                                (new_start, new_start + new_count - 1)))
        if after and not new_test and rank < 5:
            for fn in sorted(changed[path], key=lambda item: item.start):
                label = f"{fn.name} {fn.start}-{fn.end}"
                pieces.append(Piece((1, rank, path, fn.start), path,
                                    f"\n### Modified REF function {path_label(path)}:{fn.start}-{fn.end} ({fn.name})\n\n"
                                    + fenced("\n".join(after.lines[fn.start - 1:fn.end])), "modified function", label, (fn.start, fn.end)))
        # Explicit public/export declarations, including a BASE signature for
        # removed or changed exports. These are not name-based lookup hits.
        for side, items in (("REF", new_exports), ("BASE", old_exports)):
            for item in sorted(items, key=lambda fn: fn.start):
                if side == "BASE" and any(fn.name == item.name and fn.signature == item.signature for fn in new_exports):
                    continue
                label = f"{side} {item.name}:{item.start}"
                pieces.append(Piece((3, rank, path, item.start, side != "REF"), path,
                                    f"\n### Changed export {side} {path_label(path)}:{item.start} ({item.name})\n\n"
                                    + fenced(item.signature), "export signature", label))

    origins = defaultdict(set)
    callees = defaultdict(set)
    for path, functions in changed.items():
        source = repo.sources.get((ref, path))
        for fn in functions:
            origins[fn.name].add((path, fn.name))
            for callee in source.calls(fn):
                callees[callee].add((path, fn.name))

    hits = {}
    definitions = defaultdict(set)
    for path, line in repo.grep(ref, origins.keys() | callees.keys()):
        source = repo.source(ref, path)
        code = source.code[line - 1]
        fn = source.enclosing(line)
        definition = fn.name if fn and (fn.decl or fn.start) == line else None
        if definition:
            definitions[definition].add((path, line))
        calls = (set(CALL.findall(code)) - {definition}) & origins.keys()
        if calls:
            hits[path, line] = calls

    # Names such as "new", "get" and fixture "main" match unrelated symbols.
    # Retain local definitions (or the closest external candidates when there
    # is no local definition); count other ambiguous definitions as omitted.
    # This is a ranking heuristic, not a type/import resolution claim.
    sites = defaultdict(lambda: (set(), set()))
    for site, calls in hits.items():
        path, _ = site
        for name in calls:
            local = {origin for origin in origins[name] if origin[0] == path}
            if local:
                sites[site][0].update(local)
            elif not any(candidate[0] == path for candidate in definitions[name]):
                sites[site][0].update(origins[name])
            else:
                omitted[("ambiguous ambient site", path, "")] += 1
    for name, related in callees.items():
        candidates = definitions[name]
        for origin in related:
            origin_path, _ = origin
            local = {site for site in candidates if site[0] == origin_path}
            if local:
                preferred = local
            else:
                # A same-directory definition is more useful than a distant
                # overload. Include at most two external alternatives.
                preferred = set(sorted(candidates, key=lambda site: (
                    priority(site[0]),
                    PurePosixPath(site[0]).parent != PurePosixPath(origin_path).parent,
                    site))[:2])
            for site in preferred:
                sites[site][1].add(origin)
    excluded = {site for name in callees for site in definitions[name]} - sites.keys()
    for path, _ in excluded:
        omitted[("ambiguous ambient site", path, "")] += 1

    ranked = []
    for (path, line), (calls, owners) in sites.items():
        related = calls | owners
        if not related:
            continue
        tier = max(1, priority(path), min(priority(origin[0]) for origin in related))
        distance = min(0 if origin[0] == path else
                       1 if PurePosixPath(origin[0]).parent == PurePosixPath(path).parent else 2
                       for origin in related)
        # Nonlocal callee candidates are weaker evidence than direct local
        # call sites and changed hunks. Test-origin matches stay test-priority.
        if not calls and distance:
            tier = max(tier, 3)
        ranked.append(((path, line), (tier, distance, calls, owners)))

    # Keep one snippet per site; local call sites and local callee definitions
    # precede ambiguous cross-module callee names. Test-origin references remain
    # test-priority even when their names coincide with production symbols.
    seen = Counter()
    covered = defaultdict(set)
    for (path, line), (tier, distance, calls, owners) in sorted(
            ranked, key=lambda item: (item[1][0], item[1][1], not item[1][2], item[0])):
        source = repo.source(ref, path)
        start, end = max(1, line - 2), min(len(source.lines), line + 2)
        if line in covered[path] or any(fn.start <= line <= fn.end for fn in changed[path]):
            continue
        covered[path].update(range(start, end + 1))
        roles = []
        if calls:
            roles.append("caller of " + ", ".join(sorted({name for _, name in calls})))
        if owners:
            roles.append("callee of " + ", ".join(sorted({name for _, name in owners})))
        symbols = {(origin, "caller") for origin in calls} | {(origin, "callee") for origin in owners}
        order = min(seen[symbol] for symbol in symbols)
        seen.update(symbols)
        snippet = excerpt(source, start, end)
        pieces.append(Piece((5, tier, distance, order, not bool(calls), path, line), path,
                            f"\n### REF {path_label(path)}:{line} ({'; '.join(roles)})\n\n" + fenced(snippet),
                            "ambient site"))
    return sorted(pieces, key=lambda piece: piece.rank), omitted, set(changed_paths)


def omission_section(omitted, changed_paths):
    if not omitted:
        return ""
    counts = Counter()
    for (kind, _, _), count in omitted.items():
        counts[kind] += count
    header = ("\n## Omitted\n\nExcluded or over-budget evidence: "
              + "; ".join(f"{kind}: {count}" for kind, count in sorted(counts.items())) + ".\n")
    # Concrete function/range identities before the many ambient hits.
    rows = [f"- {kind}: {path_label(path)}" + (f" ({label})" if label else "")
            + (f" ×{count}" if count > 1 else "") + "\n"
            for (kind, path, label), count in sorted(omitted.items(), key=lambda item: (
                item[0][0] in {"ambient site", "ambiguous ambient site"},
                item[0][0] != "new source item", item[0][1] not in changed_paths, priority(item[0][1]),
                "fixtures" in PurePosixPath(item[0][1]).parts, item[0]))]
    body = header
    for i, row in enumerate(rows):
        tail = f"- {len(rows) - i} further omission row(s) not listed (omission inventory capped).\n"
        if byte_len(body + row) > OMITTED_BYTES - byte_len(tail):
            return body + tail
        body += row
    return body


def bounded(header, pieces, omitted, changed_paths):
    pending = omitted.copy()
    pending.update((piece.kind, piece.path, piece.label) for piece in pieces)
    selected = []
    used = byte_len(header)
    covered = defaultdict(set)
    # New public entry points and their complete helpers share the first tier
    # with changed hunks, but claim room before those hunks: otherwise a large
    # earlier file can still starve a later entry point or its dependencies.
    # Presentation retains the original (file/line) order within the tier.
    for index, piece in sorted(enumerate(pieces), key=lambda pair: (
            pair[1].rank[0], 0 if pair[1].primary else 1 if pair[1].kind == "new source item" else 2,
            pair[0])):
        key = (piece.kind, piece.path, piece.label)
        pending[key] -= 1
        if not pending[key]:
            del pending[key]
        text = piece.text
        if piece.kind == "modified function" and piece.span and all(
                line in covered[piece.path] for line in range(piece.span[0], piece.span[1] + 1)):
            # Do not spend the budget twice on a complete REF body already
            # present in the selected diff. Still name it and its full span.
            text = piece.text.split("\n\n", 1)[0] + "\n\nFull REF body is present in selected diff hunks.\n"
        size = byte_len(text)
        if used + size + byte_len(omission_section(pending, changed_paths)) <= PACKET_BYTES:
            selected.append((index, text))
            used += size
            if piece.kind == "diff hunk" and piece.span:
                covered[piece.path].update(range(piece.span[0], piece.span[1] + 1))
        elif text != piece.text:
            continue  # The full body is already available in the packet.
        elif piece.kind == "pin":
            raise ValueError(f"--file ranges exceed the {PACKET_BYTES}-byte packet budget; choose smaller ranges")
        else:
            pending[key] += 1
    packet = header + "".join(text for _, text in sorted(selected)) + omission_section(pending, changed_paths)
    assert byte_len(packet) <= PACKET_BYTES
    return packet


def build_packet(ref, base, question_path, files=()):
    with question_path.open("rb") as file:
        question = file.read(QUESTION_BYTES + 1)
    if len(question) > QUESTION_BYTES:
        raise ValueError(f"question exceeds {QUESTION_BYTES} UTF-8 bytes; shorten it before building a packet")
    question = question.decode("utf-8")
    question = question.replace("\r\n", "\n")
    if not question.strip() or "\r" in question or "\0" in question:
        raise ValueError("question must contain nonempty UTF-8 text with LF line endings")
    repo = Repo()
    ref = repo.commit(ref)
    base = repo.commit(base if base is not None else ref + "^")
    pins = pin_material(repo, ref, files)
    pieces, omitted, changed_paths = material(repo, base, ref)
    # Describe new-source selection only when the packet has such candidates;
    # keep the framing budget for existing-file-only reviews unchanged.
    first_tier = "source/changed-test hunks"
    if any(piece.kind == "new source item" for piece in pieces):
        first_tier = "new source items (public entries take priority) and source/changed-test hunks"
    header = (f"# Gemini advisory packet\n\nBASE {base}\nREF {ref}\n\n## Question\n\n{question.rstrip(chr(10))}\n"
              + f"\n## Evidence\n\nPinned REF ranges (if requested); {first_tier}; complete recognized modified REF functions; new test diffs; changed explicit export declarations; prose/generated hunks; then ambient sites. "
              "Functions and exports are lexical/AST candidates, not a resolved symbol or call graph. "
              "Over-budget pieces are omitted whole, not truncated.\n")
    return bounded(header, pins + pieces, omitted, changed_paths)
