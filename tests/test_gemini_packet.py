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
            return build_packet(ref, base, self.question, files).text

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

    def test_mixed_changed_files_claim_budget_before_ambient_callers(self):
        self.write("src/ambient.lkj", "".join(
            f"fn caller_{i}() {{ open(); }} // " + "a" * 100 + "\n" for i in range(100)))
        base = self.commit()
        self.write("formal/examples/probe.lkj", "pub fn open() {}\n")
        # These unsupported file types have no function parser. The new-file
        # diff is a single hunk, but review evidence must reach every file.
        paths = ("formal/SealAccess.lean", "formal/SealedOwners.lean",
                 "formal/check-sealed.sh", "formal/sealed-owners.md")
        for path in paths:
            prefix = {".lean": "theorem t{n} : True := by trivial -- ",
                      ".sh": "# check {n}: ", ".md": "- Rule {n}: "}[Path(path).suffix]
            self.write(path, "".join(prefix.format(n=i) + "x" * 90 + "\n" for i in range(90)))
        self.commit()
        with patch("gemini_packet.PACKET_BYTES", 12000):
            packet = self.packet(base=base)
        evidence, omitted = packet.split("## Omitted", 1)
        for path in paths:
            with self.subTest(path=path):
                self.assertIn(f'### Diff "{path}"', evidence)
                self.assertIn(f'"{path}"', omitted)
        self.assertIn('### New REF item "formal/examples/probe.lkj"', evidence)
        self.assertNotIn('### REF "src/ambient.lkj"', evidence)
        self.assertLessEqual(len(packet.encode()), 12000)

    def test_plain_question_words_cannot_displace_changed_hunks(self):
        for name in ("attached", "maximum", "measured", "handle", "scope", "RetainedHandle"):
            self.write(f"unrelated/{name}.py",
                       f"def {name}():\n" + "    # " + "noise" * 160 + "\n    return 1\n")
        for name in ("a", "b"):
            self.write(f"formal/{name}.lean", "-- " + "old_" + name * 500 + "\n")
        self.commit()
        for name in ("a", "b"):
            self.write(f"formal/{name}.lean", "-- " + "new_" + name * 500 + "\n")
        self.commit()
        self.question.write_text("Review the attached and measured experiment. Check the maximum, "
                                 "handle and scope. Is RetainedHandle relevant?")
        with patch("gemini_packet.PACKET_BYTES", 4_000):
            packet = self.packet()
        evidence = packet.split("## Evidence", 1)[1].split("## Omitted", 1)[0]
        self.assertIn('### Diff "formal/a.lean"', evidence)
        self.assertIn('### Diff "formal/b.lean"', evidence)
        for name in ("attached", "maximum", "measured", "handle", "scope"):
            self.assertNotIn(f'Question REF "unrelated/{name}.py"', evidence)
        self.assertLessEqual(len(packet.encode()), 4_000)
        # A deliberate identifier reference is still eligible outside the diff.
        self.question.write_text("Review `handle` and RetainedHandle.")
        evidence = self.packet().split("## Evidence", 1)[1].split("## Omitted", 1)[0]
        self.assertIn('Question REF "unrelated/handle.py"', evidence)
        self.assertIn('Question REF "unrelated/RetainedHandle.py"', evidence)
        self.question.write_text('Review "handle" and \'scope\'.')
        evidence = self.packet().split("## Evidence", 1)[1].split("## Omitted", 1)[0]
        self.assertIn('Question REF "unrelated/handle.py"', evidence)
        self.assertIn('Question REF "unrelated/scope.py"', evidence)

    def test_question_promotes_changed_file_by_unique_basename(self):
        self.write("formal/Controls.lean", "-- " + "c" * 1_100 + "\n")
        self.write("formal/CounterSlots.lean", "-- " + "s" * 1_100 + "\n")
        self.commit()
        with patch("gemini_packet.PACKET_BYTES", 2_050):
            unpinned = self.packet().split("## Omitted", 1)[0]
            self.question.write_text("Review CounterSlots.lean.\n")
            packet = self.packet()
        evidence, omitted = packet.split("## Omitted", 1)
        self.assertIn('### Diff "formal/Controls.lean"', unpinned)
        self.assertNotIn('### Diff "formal/CounterSlots.lean"', unpinned)
        self.assertIn('### Diff "formal/CounterSlots.lean"', evidence)
        self.assertNotIn('### Diff "formal/Controls.lean"', evidence)
        self.assertIn('diff hunk: "formal/Controls.lean"', omitted)
        self.assertLessEqual(len(packet.encode()), 2_050)

    def test_sunsun_question_pins_java_symbol_hunks_and_gpu_range(self):
        field = ("class DiffuseField {\n    // OLD_FIELD\n" +
                 "    // " + "f" * 900 + "\n" +
                 "    // " + "i" * 900 + "\n    // OLD_FIELD_TAIL\n}\n")
        history = "class DisplayHistory {\n    void confirm(int slot) {\n        oldConfirm(slot);\n    }\n}\n"
        self.write("src/DiffuseField.java", field)
        self.write("src/DisplayHistory.java", history)
        self.write("src/GpuTransfer.java", "class GpuTransfer {\n  void upload() {\n    GPU_UPLOAD();\n  }\n}\n")
        self.commit()
        self.write("src/DiffuseField.java", field.replace("OLD_FIELD", "NEW_FIELD").replace("f" * 900, "F" * 900)
                   .replace("i" * 900, "I" * 900))
        self.write("src/DisplayHistory.java", history.replace("oldConfirm", "NEW_CONFIRM"))
        self.write("src/AAA.java", "class AAA {\n" + ("    // " + "noise" * 100 + "\n") * 70 + "}\n")
        self.commit()
        self.question.write_text("Review DiffuseField, confirm, and the GPU upload in `GpuTransfer.java:2–4`.")
        with patch("gemini_packet.PACKET_BYTES", 7_000):
            packet = self.packet()
        evidence = packet.split("## Evidence", 1)[1].split("## Omitted", 1)[0]
        field_hunk = next(block for block in evidence.split("\n### ") if 'Diff "src/DiffuseField.java"' in block)
        self.assertIn("NEW_FIELD_TAIL", field_hunk)
        self.assertIn("F" * 900, field_hunk)
        self.assertIn('Diff "src/DisplayHistory.java" — confirm', evidence)
        self.assertIn("NEW_CONFIRM(slot)", evidence)
        self.assertIn("2:   void upload() {\n3:     GPU_UPLOAD();\n4:   }", evidence)
        self.assertLess(evidence.index("GPU_UPLOAD()"), evidence.index('Diff "src/AAA.java"'))
        self.assertLessEqual(len(packet.encode()), 7_000)

    def test_example_language_question_pins_lean_hunks_and_probe_range_before_noise(self):
        self.write("tools/probe.sh", "#!/bin/sh\n" + "check " + "p" * 2_300 + "\nprintf PROBE_TAIL\n")
        self.commit()
        lean = ("theorem named : True := by trivial\n-- " + "x" * 2_300 + "\n-- LEAN_TAIL\n")
        self.write("formal/SealAccess.lean", lean)
        self.write("formal/SealedOwners.lean", lean.replace("LEAN_TAIL", "OWNERS_TAIL"))
        self.write("compiler/AAA.lean", ("-- " + "n" * 100 + "\n") * 250)
        self.commit()
        self.question.write_text("Check SealAccess.lean, `formal/SealedOwners.lean`, and `tools/probe.sh` lines 2-3.")
        with patch("gemini_packet.PACKET_BYTES", 9_000):
            packet = self.packet()
        evidence = packet.split("## Evidence", 1)[1].split("## Omitted", 1)[0]
        self.assertIn("3: printf PROBE_TAIL", evidence)
        for path, tail in [("formal/SealAccess.lean", "LEAN_TAIL"), ("formal/SealedOwners.lean", "OWNERS_TAIL")]:
            hunk = next(block for block in evidence.split("\n### ") if f'Diff "{path}"' in block)
            self.assertIn("x" * 2_300, hunk)
            self.assertIn(tail, hunk)
        if 'Diff "compiler/AAA.lean"' in evidence:
            self.assertLess(evidence.index("OWNERS_TAIL"), evidence.index('Diff "compiler/AAA.lean"'))
        self.assertLessEqual(len(packet.encode()), 9_000)

    def test_named_overflow_reports_every_cut_range_to_packet_and_cli(self):
        self.write("formal/SealAccess.lean", "kept\n" + ("-- " + "界" * 9_000 + "\n") * 2)
        self.commit()
        self.write("other.lean", "-- small change\n")
        self.write("Spill.lean", "-- " + "界" * 9_000 + "\n")
        self.commit()
        self.question.write_text("Review SealAccess.lean:1, SealAccess.lean:2, `formal/SealAccess.lean:3` and Spill.lean.")
        result = subprocess.run([sys.executable, "-I", str(ROOT / "bin/crew-adapters"), "gemini",
                                 "packet", "HEAD", "--question", str(self.question)],
                                cwd=self.repo, capture_output=True, timeout=5, check=True)
        evidence, omitted = result.stdout.decode().split("## Omitted", 1)
        self.assertIn("1: kept", evidence)
        self.assertNotIn("界", evidence)
        for entry in ('question range: "formal/SealAccess.lean" (2-2)',
                      'question range: "formal/SealAccess.lean" (3-3)', 'question diff hunk: "Spill.lean"'):
            self.assertIn(entry, omitted)
            self.assertIn(entry, result.stderr.decode())
        self.assertLessEqual(len(result.stdout), PACKET_BYTES)

    def test_named_unchanged_type_body_and_deleted_method_hunk(self):
        self.write("cache.py", "@sealed\nclass CacheRecord:\n    # STABLE_FIELD\n    token: str\n")
        self.write("Render.java", "class Render {\n    void dropFrame() {\n        removeOldFrame();\n    }\n}\n")
        self.commit()
        self.write("Render.java", "class Render {}\n")
        self.commit()
        self.question.write_text("How do CacheRecord and dropFrame relate?")
        evidence = self.packet().split("## Evidence", 1)[1]
        self.assertIn('Question REF "cache.py":1-4 (CacheRecord)', evidence)
        self.assertIn("1: @sealed\n2: class CacheRecord:", evidence)
        self.assertIn('Diff "Render.java" — dropFrame', evidence)
        self.assertIn("-        removeOldFrame();", evidence)
        self.assertIn('Question REF "cache.py":1-4 (CacheRecord)', self.packet(base="HEAD"))

    def test_question_excerpt_uses_relevant_ref_lines_within_cap(self):
        path = "formal/sealed-binding.md"
        filler = "Background " + "界" * 55 + "\n"
        rule = "Slots preserve the sealed trust boundary under delegation."
        self.write(path, "INTRO_MARKER\n" + filler * 80 + rule + "\n" + filler * 25)
        self.commit()
        self.write("formal/CounterSlots.lean", "-- change\n")
        self.commit()
        (self.repo / path).write_text("WORKTREE_ONLY")
        self.question.write_text(f"How does `{path}` define the delegation trust boundary?")
        packet = self.packet()
        start = packet.index(f'### Question REF "{path}"')
        section = packet[start:].split("\n###", 1)[0]
        self.assertIn(f"82: {rule}", section)
        self.assertNotIn("INTRO_MARKER", section)
        self.assertNotIn("WORKTREE_ONLY", packet)
        self.assertLessEqual(len(section.encode()), 2_048)

    def test_question_ignores_ambiguous_missing_and_excluded_names(self):
        self.write("Spec.md", "root spec\n")
        self.write("formal/Spec.md", "nested spec\n")
        self.write("formal/Sealed Slots.md", "quotation test\n")
        self.write("briefs/private.md", "PRIVATE BRIEF\n")
        self.write("old.md", "removed spec\n")
        self.commit()
        self.git("rm", "old.md")
        self.commit()
        self.question.write_text(
            'Review Spec.md, missing.md, wrong/Spec.md, old.md, briefs/private.md and "formal/Sealed Slots.md".')
        evidence = self.packet().split("## Evidence", 1)[1]
        self.assertIn('### Question REF "formal/Sealed Slots.md"', evidence)
        self.assertIn("quotation test", evidence)
        self.assertNotIn("root spec", evidence)
        self.assertNotIn("nested spec", evidence)
        self.assertNotIn("missing.md", evidence)
        self.assertNotIn("PRIVATE BRIEF", evidence)
        self.assertNotIn('### Question REF "old.md"', evidence)
        self.question.write_text("Review `./Spec.md` and `formal/Spec.md:1`.")
        packet = self.packet()
        self.assertIn('### Question REF "Spec.md"', packet)
        self.assertIn('### Question REF "formal/Spec.md"', packet)

    def test_question_overflow_preserves_explicit_pin_and_lists_named_omissions(self):
        for path in ("a.md", "z.md"):
            self.write(path, "Rule " + "界" * 300 + "\n")
        self.write("extra.md", "prefix\n" + "explicit " + "z" * 260 + "\nsuffix\n")
        self.commit()
        self.write("src/change.lean", "-- " + "d" * 700 + "\n")
        self.commit()
        self.question.write_text("Review z.md before a.md and z.md again.")
        with patch("gemini_packet.PACKET_BYTES", 2_300), patch("gemini_packet.OMITTED_BYTES", 0):
            packet = self.packet(files=["extra.md:2-2"])
        evidence, omitted = packet.split("## Omitted", 1)
        pin = evidence.index('### Pinned REF "extra.md":2-2')
        named = evidence.index('### Question REF "z.md"')
        self.assertLess(pin, named)
        self.assertNotIn("prefix", evidence)
        self.assertNotIn('### Question REF "a.md"', evidence)
        self.assertEqual(evidence.count('### Question REF "z.md"'), 1)
        self.assertIn('question excerpt: "a.md"', omitted)
        self.assertIn('diff hunk: "src/change.lean"', omitted)
        self.assertLessEqual(len(packet.encode()), 2_300)

        with patch("gemini_packet.PACKET_BYTES", 1_900):
            packet = self.packet(files=["extra.md:2-2"])
        evidence, omitted = packet.split("## Omitted", 1)
        self.assertIn('### Pinned REF "extra.md":2-2', evidence)
        for path in ("z.md", "a.md"):
            self.assertNotIn(f'### Question REF "{path}"', evidence)
            self.assertIn(f'question excerpt: "{path}"', omitted)
        self.assertLessEqual(len(packet.encode()), 1_900)

    def test_many_large_paths_have_bounded_omission_inventory(self):
        for n in range(100):
            self.write(f"tests/{n:03d}-{'z' * 100}.rs", "// " + "x" * 26_000 + "\n")
        self.commit()
        packet = self.packet()
        self.assertLessEqual(len(packet.encode("utf-8")), PACKET_BYTES)
        omitted = packet.split("## Omitted", 1)[1]
        for n in range(100):
            self.assertIn(f'"tests/{n:03d}-{"z" * 100}.rs"', omitted)

    def test_hunk_fragments_preserve_lines_coordinates_and_no_newline_marker(self):
        from gemini_packet import hunk_parts
        # A middle-file replacement with an indivisible long Unicode line and
        # a no-newline marker. Fragments can be deletion- or insertion-only.
        original = ("@@ -7,3 +7,4 @@ context\n unchanged\n-" + "界" * 20 + "\n"
                    "-tail\n\\ No newline at end of file\n+new\n+" + "x" * 45 + "\n"
                    "+end\n\\ No newline at end of file\n")
        with patch("gemini_packet.DIFF_CHUNK_BYTES", 40):
            parts = list(hunk_parts(original))
        self.assertEqual([part.split("\n", 1)[0] for part in parts], [
            "@@ -7,1 +7,1 @@ context", "@@ -8,1 +7,0 @@ context",
            "@@ -9,1 +8,1 @@ context", "@@ -9,0 +9,1 @@ context",
            "@@ -9,0 +10,1 @@ context"])
        self.assertEqual("".join(part.split("\n", 1)[1] for part in parts),
                         original.split("\n", 1)[1])
        with patch("gemini_packet.DIFF_CHUNK_BYTES", 10):
            self.assertEqual(list(hunk_parts("@@ -0,0 +1,2 @@\n+one\n+two\n")),
                             ["@@ -0,0 +1,2 @@\n+one\n+two\n"])
            self.assertEqual(list(hunk_parts("@@ -1,2 +0,0 @@\n-one line\n-two line\n")),
                             ["@@ -1,1 +0,0 @@\n-one line\n", "@@ -2,1 +0,0 @@\n-two line\n"])

    def test_omission_inventory_reserves_changed_paths_not_ambient_details(self):
        from collections import Counter
        from gemini_packet import omission_section
        changed = {"a.lean", "b.sh", "c.md"}
        omitted = Counter({("diff hunk", path, str(i)): 1 for path in changed for i in range(20)})
        omitted.update({("ambiguous ambient site", f"ambient/{i}.rs", ""): 1 for i in range(100)})
        inventory = omission_section(omitted, changed, limit=300)
        for path in changed:
            self.assertIn(f'- diff hunk: "{path}"', inventory)
        self.assertIn("further omission row(s) not listed", inventory)
        self.assertNotIn('"ambient/', inventory)
        self.assertLessEqual(len(inventory.encode()), 300)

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
        self.assertIn("Full REF body is present in selected evidence.", packet)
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
