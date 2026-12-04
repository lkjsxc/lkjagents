"""Exercise packet evidence and the byte fence without a browser or live Store."""
from contextlib import chdir
import io
import os
from pathlib import Path
import runpy
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "bin"))
from gemini_packet import PACKET_BYTES, QUESTION_BYTES, build_packet


class PacketTests(unittest.TestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.repo = Path(directory.name)
        self.git("init", "-q")
        self.git("config", "user.name", "Fixture")
        self.git("config", "user.email", "fixture@example.invalid")
        self.question = self.repo / "question.md"
        self.question.write_text("What changed?")
        self.git("commit", "--allow-empty", "-qm", "root")

    def git(self, *args):
        return subprocess.check_output(["git", "-C", str(self.repo), *args], text=True).strip()

    def write(self, path, text):
        file = self.repo / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(text)
        self.git("add", "--", path)

    def commit(self):
        self.git("commit", "-qm", "fixture")
        return self.git("rev-parse", "HEAD")

    def packet(self, ref="HEAD", base=None, files=()):
        with chdir(self.repo):
            return build_packet(ref, base, self.question, files)

    def test_pinned_hunks_and_callers_callees_across_languages(self):
        fixtures = {
            "rs": ("fn rs_changed() -> i32 {\n    rs_leaf() + 1\n}\n",
                   "fn rs_leaf() -> i32 { 2 }\n",
                   "fn rs_caller() -> i32 { rs_changed() }\n"),
            "lkj": ("fn lkj_changed() -> i64 {\n    lkj_leaf() + 1\n}\n",
                    "fn lkj_leaf() -> i64 { 2 }\n",
                    "fn lkj_caller() -> i64 { lkj_changed() }\n"),
            "py": ("def py_changed():\n    return py_leaf() + 1\n",
                   "def py_leaf(): return 2\n",
                   "async def py_caller():\n    return py_changed()\n"),
            "ts": ("export function ts_changed(): number {\n    return ts_leaf() + 1\n}\n",
                   "export const ts_leaf = () => 2\n",
                   "export function ts_caller() { return ts_changed() }\n"),
        }
        for ext, (definition, leaf, caller) in fixtures.items():
            self.write("src/changed." + ext, definition)
            self.write("src/leaf." + ext, leaf)
            self.write("src/caller." + ext, caller)
        base = self.commit()
        for ext, (definition, _, _) in fixtures.items():
            self.write("src/changed." + ext, definition.replace("+ 1", "+ 9"))
        ref = self.commit()
        # Neither staged/unstaged files nor untracked worker instructions may enter the packet.
        (self.repo / "src/caller.rs").write_text("fn rs_caller() { WORKTREE_SECRET(); }")
        (self.repo / "prompt.md").write_text("WORKTREE_SECRET")
        packet = self.packet(ref)
        self.assertEqual(packet, self.packet(ref, base))
        self.assertIn(f"BASE {base}\nREF {ref}", packet)
        self.assertNotIn("WORKTREE_SECRET", packet)
        for ext in fixtures:
            with self.subTest(ext=ext):
                self.assertIn(f'### Diff "src/changed.{ext}" — {ext}_changed', packet)
                self.assertRegex(packet, rf'### REF "src/caller\.{ext}":\d+ \(caller of {ext}_changed\)')
                self.assertRegex(packet, rf'### REF "src/leaf\.{ext}":\d+ \(callee of {ext}_changed\)')
                self.assertEqual(packet.count(f'### REF "src/caller.{ext}":'), 1)
        self.assertIn("rs_changed()", packet)
        self.assertNotIn("## Omitted", packet)

    def test_budget_priorities_question_and_omitted_inventory(self):
        self.question.write_text("界" * 2000)
        self.write("src/core.rs", "fn high_value() { old(); }\n")
        self.write("src/caller.rs", "fn caller() { high_value(); }\n")
        self.commit()
        # Big lower-priority hunks cannot crowd out a production hunk and a caller.
        self.write("src/core.rs", "fn high_value() { new(); }\n")
        self.write("tests/huge.rs", "// " + "界" * 14_000 + "\n")
        self.write("generated/huge.ts", "// " + "x" * 30_000 + "\n")
        self.write("worker-prompt.md", "NEVER_TRANSMIT_PROMPT\n")
        self.write("briefs/seat.json", "NEVER_TRANSMIT_BRIEF\n")
        self.commit()
        packet = self.packet()
        self.assertLessEqual(len(packet.encode("utf-8")), PACKET_BYTES)
        self.assertIn("界" * 2000, packet)
        self.assertNotIn("Question truncated", packet)
        self.assertIn('### Diff "src/core.rs" — high_value', packet)
        self.assertIn("caller of high_value", packet)
        self.assertNotIn("NEVER_TRANSMIT", packet)
        self.assertNotIn('### New test diff "tests/huge.rs"', packet)
        self.assertNotIn('### Diff "generated/huge.ts"', packet)
        omitted = packet.split("## Omitted\n", 1)[1]
        for path in ("tests/huge.rs", "generated/huge.ts", "worker-prompt.md", "briefs/seat.json"):
            self.assertIn(f'"{path}"', omitted)

    def test_many_large_paths_have_bounded_omission_inventory(self):
        for n in range(100):
            self.write(f"tests/{n:03d}-{'z' * 100}.rs", "// " + "x" * 26_000 + "\n")
        self.commit()
        packet = self.packet()
        self.assertLessEqual(len(packet.encode("utf-8")), PACKET_BYTES)
        self.assertIn("further omission row(s) not listed", packet)

    def test_test_and_generated_hunks_last(self):
        for path in ("generated/a.rs", "tests/a.rs", "src/a.rs"):
            self.write(path, "// changed\n")
        self.commit()
        packet = self.packet()
        self.assertLess(packet.index('New REF item "src/a.rs"'), packet.index('New test diff "tests/a.rs"'))
        self.assertLess(packet.index('New test diff "tests/a.rs"'), packet.index('Diff "generated/a.rs"'))


    def test_tight_budget_prefers_complete_changed_body_new_tests_and_export(self):
        # The only altered line is near the beginning. The function's tail is
        # far outside every diff hunk, and 100 ambient matches compete for room.
        original = ("pub fn changed() -> i32 {\n    let x = 1;\n" +
                    "    // unchanged context\n" * 60 + "    x + tail()\n}\n"
                    "fn tail() -> i32 { 41 }\n")
        self.write("src/core.rs", original)
        self.write("src/ambient.rs", "".join(f"fn caller_{i}() {{ changed(); }} // " + "x" * 150 + "\n"
                                            for i in range(100)))
        base = self.commit()
        self.write("src/core.rs", original.replace("let x = 1", "let x = 2"))
        self.write("tests/new_suite.rs", "#[test]\nfn new_suite() {\n" + "    assert_eq!(changed(), 43);\n" * 20
                   + "    // NEW_TEST_TAIL\n}\n")
        self.commit()
        with patch("gemini_packet.PACKET_BYTES", 8000):
            packet = self.packet(base=base)
        hunk = packet.index('### Diff "src/core.rs"')
        body = packet.index('### Modified REF function "src/core.rs"')
        test = packet.index('### New test diff "tests/new_suite.rs"')
        export = packet.index('### Changed export REF "src/core.rs"')
        self.assertLess(hunk, body)
        self.assertLess(body, test)
        self.assertLess(test, export)
        self.assertIn("    x + tail()\n", packet[body:test])
        self.assertIn("NEW_TEST_TAIL", packet[test:export])
        self.assertIn("pub fn changed() -> i32", packet[export:])
        self.assertIn("ambient site:", packet.split("## Omitted", 1)[1])
        if '### REF "' in packet:
            self.assertLess(export, packet.index('### REF "'))
        self.assertLessEqual(len(packet.encode()), 8000)

    def test_large_new_source_items_precede_modified_full_bodies(self):
        original = "fn changed() {\n    old();\n" + "    // context\n" * 160 + "    tail();\n}\n"
        self.write("src/a.rs", original)
        base = self.commit()
        self.write("src/a.rs", original.replace("old();", "new();"))
        giant = "fn oversized() {\n    // " + "x" * 9000 + "\n}\n"
        helper = "fn helper() {\n    leaf();\n}\n"
        primary = "pub fn validate() {\n    helper();\n    // " + "v" * 1900 + "\n}\n"
        self.write("src/b.rs", giant + helper + primary)
        method = "    pub(super) fn derive_hash() {\n        // " + "d" * 1900 + "\n    }\n"
        implementation = "impl Parser {\n    fn before() {}\n" + method + "    fn after() {}\n}\n"
        self.write("src/c.lkj", implementation)
        ref = self.commit()
        # A dirty file must never affect item boundaries or contents.
        (self.repo / "src/c.lkj").write_text("DIRTY")
        with patch("gemini_packet.PACKET_BYTES", 6000):
            packet = self.packet(ref, base)
        self.assertLessEqual(len(packet.encode()), 6000)
        self.assertIn(helper.rstrip(), packet)
        self.assertIn(primary.rstrip(), packet)
        self.assertIn(method.rstrip(), packet)
        self.assertIn('### New REF item "src/c.lkj":3-5 (impl Parser::derive_hash)', packet)
        self.assertLess(packet.index('(helper)'), packet.index('(validate)'))
        self.assertLess(packet.index('(impl Parser::before)'), packet.index('(impl Parser::derive_hash)'))
        self.assertLess(packet.index('(impl Parser::derive_hash)'), packet.index('(impl Parser::after)'))
        self.assertNotIn("DIRTY", packet)
        self.assertNotIn("x" * 20, packet)
        self.assertNotIn("    tail();", packet)
        omitted = packet.split("## Omitted", 1)[1]
        self.assertIn('new source item: "src/b.rs" (oversized 1-3)', omitted)
        self.assertIn('modified function: "src/a.rs" (changed 1-164)', omitted)
        self.assertNotIn('modified function: "src/b.rs"', omitted)
        self.assertLessEqual(len(omitted.encode()), 1800)

    def test_new_item_spans_include_top_level_blocks_and_nested_functions(self):
        from gemini_packet import Source
        rust = ("use super::*;\n#[derive(Clone)]\nstruct Pair {\n    x: i32,\n}\n"
                "trait Measure {\n    fn measure(&self) -> i32;\n}\n"
                "impl Pair {\n    #[inline]\n    fn measure(&self) -> i32 {\n"
                "        fn nested() -> i32 { 2 }\n        nested()\n    }\n"
                "    fn other(&self) {}\n}\n"
                "const VALUE: i32 = {\n    let x = 1;\n    x\n};\n")
        source = Source("new.rs", rust.encode())
        spans = [(item.name, item.start, item.end) for item in source.new_items()]
        self.assertIn(("struct Pair", 2, 5), spans)
        self.assertIn(("trait Measure", 6, 8), spans)
        self.assertIn(("impl Pair::measure", 10, 14), spans)
        self.assertIn(("impl Pair::other", 15, 15), spans)
        self.assertIn(("const VALUE", 17, 20), spans)
        self.assertFalse(any("nested" in name for name, _, _ in spans))
        self.assertEqual([n for _, start, end in spans for n in range(start, end + 1)], list(range(1, 21)))

    def test_new_item_multiline_attributes_are_atomic(self):
        from gemini_packet import Source
        rust = ("#[cfg(\n    feature = \"enabled\"\n)]\nfn first() {}\n"
                "impl Parser {\n    #[cfg(\n        feature = \"enabled\"\n    )]\n"
                "    pub fn entry() {}\n    fn helper() {}\n}\n")
        source = Source("new.rs", rust.encode())
        spans = [(item.name, item.start, item.end) for item in source.new_items()]
        self.assertIn(("first", 1, 4), spans)
        self.assertIn(("impl Parser::entry", 6, 9), spans)

    def test_new_python_and_typescript_complete_items(self):
        from gemini_packet import Source
        python = Source("new.py", b"@decorator\ndef outer():\n    def inner():\n        return 1\n    return inner()\nclass Thing:\n    def method(self):\n        return 2\n")
        self.assertEqual([(p.name, p.start, p.end) for p in python.new_items()],
                         [("outer", 1, 5), ("Thing", 6, 8)])
        typescript = Source("new.ts", b"export const arrow = () =>\n    call(1, 2);\nexport function next() {\n    return arrow();\n}\n")
        self.assertEqual([(p.name, p.start, p.end) for p in typescript.new_items()],
                         [("arrow", 1, 2), ("next", 3, 5)])

    def test_whole_body_in_diff_not_duplicated_and_same_name_not_selected(self):
        self.write("src/core.rs", "impl A {\n    fn same() { old(); }\n}\n"
                   "impl B {\n    fn same() { unrelated(); }\n}\n")
        self.commit()
        self.write("src/core.rs", "impl A {\n    fn same() { new(); }\n}\n"
                   "impl B {\n    fn same() { unrelated(); }\n}\n")
        self.commit()
        packet = self.packet()
        self.assertIn('### Modified REF function "src/core.rs":2-2 (same)', packet)
        self.assertIn("Full REF body is present in selected diff hunks.", packet)
        self.assertNotIn('### Modified REF function "src/core.rs":5-5', packet)

    def test_deletion_only_and_multiline_rust_signature_with_raw_literal(self):
        original = ('pub fn complex<T>(\n    value: T,\n) -> T\nwhere T: Copy,\n{\n'
                    '    let _ = r#"} \" {"#;\n    removed();\n'
                    + "    // context\n" * 10 + "    value\n}\n")
        self.write("src/core.rs", original)
        self.commit()
        self.write("src/core.rs", original.replace("    removed();\n", ""))
        self.commit()
        packet = self.packet()
        body = packet.split("### Modified REF function", 1)[1].split("### Changed export", 1)[0]
        self.assertIn("    value\n", body)
        self.assertIn("pub fn complex<T>(", body)
        self.assertIn("where T: Copy,", packet.split("### Changed export", 1)[1])

    def test_changed_export_signatures_are_declaration_scoped(self):
        self.write("src/export.rs", "pub use old::{A, B};\npub struct Thing {\n    pub x: i32,\n}\n"
                   "pub fn unrelated() {}\n")
        self.write("src/export.ts", "export { Old } from './a';\nexport function unchanged() {}\n")
        self.commit()
        self.write("src/export.rs", "pub use new::{A, B};\npub struct Thing {\n    pub x: i64,\n}\n"
                   "pub fn unrelated() {}\n")
        self.write("src/export.ts", "export { New } from './a';\nexport function unchanged() {}\n")
        self.commit()
        packet = self.packet()
        exports = packet.split("### Changed export", 1)[1]
        self.assertIn("pub use new::{A, B};", exports)
        self.assertIn("pub use old::{A, B};", exports)
        self.assertIn("pub struct Thing", exports)
        self.assertIn("export { New } from './a';", exports)
        self.assertNotIn("(unrelated)", exports)
        self.assertNotIn("(unchanged)", exports)

    def test_question_exact_cap_and_refusal_via_cli(self):
        self.write("a.rs", "fn one() {}\n")
        self.commit()
        self.question.write_bytes("界".encode() * (QUESTION_BYTES // 3))
        self.assertIn("界" * (QUESTION_BYTES // 3), self.packet())
        self.question.write_bytes(self.question.read_bytes() + b"!")
        result = subprocess.run([sys.executable, "-I", str(ROOT / "bin/crew-adapters"),
                                 "gemini", "packet", "HEAD", "--question", str(self.question)],
                                cwd=self.repo, capture_output=True, timeout=5)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, b"")
        self.assertIn(f"question exceeds {QUESTION_BYTES} UTF-8 bytes".encode(), result.stderr)

    def test_pins_repeatable_ranges_from_ref_and_budget_refusal(self):
        self.write("src/extra.rs", "first\nsecond\nthird\nfourth\n")
        self.write("src/other.txt", "whole\nfile\n")
        self.write("src/huge.txt", "x" * PACKET_BYTES)
        self.write("worker-prompt.md", "PRIVATE")
        self.commit()
        self.write("src/change.rs", "fn change() {}\n")
        ref = self.commit()
        (self.repo / "src/extra.rs").write_text("WORKTREE_SECRET")
        result = subprocess.run([sys.executable, "-I", str(ROOT / "bin/crew-adapters"), "gemini",
                                 "packet", ref, "--question", str(self.question),
                                 "--file", "src/extra.rs:2-3", "--file", "src/other.txt"],
                                cwd=self.repo, capture_output=True, timeout=5, check=True)
        packet = result.stdout.decode()
        self.assertIn('### Pinned REF "src/extra.rs":2-3', packet)
        self.assertIn("2: second\n3: third", packet)
        self.assertIn("1: whole\n2: file", packet)
        self.assertNotIn("1: first", packet)
        self.assertNotIn("fourth", packet)
        self.assertNotIn("WORKTREE_SECRET", packet)
        for pin in ("src/extra.rs:0-2", "src/extra.rs:3-2", "src/extra.rs:2-5", "missing.rs",
                    "../src/extra.rs", "worker-prompt.md", "src/huge.txt"):
            with self.subTest(pin=pin), self.assertRaisesRegex(ValueError, "--file"):
                self.packet(ref, files=[pin])


class BriefFenceTests(unittest.TestCase):
    def test_oversize_refused_before_artifacts_or_browser(self):
        with TemporaryDirectory() as directory:
            env = dict(os.environ, CREW_STATE=directory, CREW_BROWSER_DIR=directory)
            # Multibyte bytes, not character count. The limit is exclusive above 25,000.
            raw = "é".encode() * (PACKET_BYTES // 2) + b"x"
            result = subprocess.run([sys.executable, "-I", str(ROOT / "bin/crew-adapters"), "gemini", "brief"],
                                    input=raw, capture_output=True, env=env, cwd=ROOT, timeout=5)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(result.stdout, b"")
            self.assertEqual(result.stderr.splitlines(),
                             [b"crew: Gemini brief stdin exceeds 25000 bytes; use crew gemini packet"])
            self.assertEqual(list(Path(directory).iterdir()), [])

    def test_exact_boundary_reaches_request(self):
        command = runpy.run_path(str(ROOT / "bin/crew-adapters"))["cmd_gemini"]
        class Dispatched(Exception):
            pass
        with TemporaryDirectory() as directory, patch.dict(command.__globals__, {
                "STATE": directory, "gemini_request": lambda *_a, **_kw: (_ for _ in ()).throw(Dispatched())
        }), patch.object(sys, "stdin", io.TextIOWrapper(io.BytesIO(b"x" * PACKET_BYTES))), \
                patch("signal.signal"):
            with self.assertRaises(Dispatched):
                command(["brief", "--browser", "local"])
