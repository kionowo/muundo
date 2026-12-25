"""The runtime proof harness must fail closed before judging static answers."""
import contextlib
import io
import os
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
import rule_proofs as proofs


class RuntimeProofs(unittest.TestCase):
    def test_runtime_error_is_not_a_successful_trace(self):
        with self.assertRaises(subprocess.CalledProcessError):
            proofs.run_it([sys.executable, "-c", "raise RuntimeError('failed')"], ".")

    def test_compile_error_stops_before_runtime(self):
        case = {"lang": "cpp", "entry": "bad.cc"}
        with patch.object(proofs, "run_it", side_effect=subprocess.CalledProcessError(1, "g++")) as run:
            with self.assertRaises(subprocess.CalledProcessError):
                proofs.build_and_run(case, ".", ".")
        self.assertEqual(run.call_count, 1)

    def test_wrong_trace_stops_before_static_judgement(self):
        case = {"files": {}, "stdout": ["a"]}
        with patch.object(proofs, "build_and_run", return_value="b\n"), patch.object(proofs, "answered") as answer:
            with self.assertRaisesRegex(ValueError, "trace mismatch"):
                proofs.run_case(case, "unused")
            answer.assert_not_called()

    def test_failed_case_makes_the_command_fail(self):
        """The report of the failed case is CAPTURED and checked: printed, its
        `FAILED: bad trace` read as a failure of this suite."""
        printed = io.StringIO()
        with patch.object(proofs, "CASES", [{"name": "bad"}]), patch.object(proofs, "run_case", side_effect=ValueError("bad trace")), patch.object(sys, "argv", ["rule_proofs"]), contextlib.redirect_stdout(printed):
            self.assertEqual(proofs.main(), 1)
        self.assertIn("failed executions or traces: 1", printed.getvalue())

    def test_tsc_is_found_where_the_corpora_keep_it(self):
        """No `scripts/node_modules`: the corpora's own TypeScript is used."""
        corpus = tempfile.mkdtemp()
        tsc = os.path.join(corpus, ".tools", "tsc", "node_modules", "typescript", "bin", "tsc")
        os.makedirs(os.path.dirname(tsc))
        open(tsc, "w", encoding="utf-8").close()
        here = os.path.join(os.path.dirname(os.path.abspath(proofs.__file__)), "node_modules")
        if os.path.exists(os.path.join(here, "typescript", "bin", "tsc")):
            self.skipTest("scripts/node_modules holds a tsc, which comes first")
        self.assertEqual(proofs.the_typescript_compiler({"MUUNDO_CORPUS_ROOT": corpus}), tsc)


if __name__ == "__main__":
    unittest.main()
