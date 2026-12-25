import unittest
from corpus_call_sites import compare_call_sites


def edge(line, callee, resolution="in_tree"):
    return dict(file_path="case.py", line_number=line, caller="case.py::<module>",
                callee="case.py::" + callee, resolution=resolution)


class SiteMeasurement(unittest.TestCase):
    def test_correct_call_elsewhere_cannot_hide_wrong_site(self):
        expected = [edge(4, "a"), edge(5, "b"), edge(6, "a")]
        report = {"call_edges": [edge(4, "b"), edge(5, "b"), edge(6, "a")]}
        result = compare_call_sites(expected, report)
        self.assertEqual(result["correct"], 2)
        self.assertEqual(result["false_in_tree"], 1)
        self.assertEqual(result["missed"], 1)

    def test_multiplicity_is_preserved_and_line_ambiguity_declared(self):
        result = compare_call_sites([edge(4, "a"), edge(4, "b")],
                                    {"call_edges": [edge(4, "b"), edge(4, "b")]})
        self.assertEqual(result["correct"], 1)
        self.assertEqual(result["false_in_tree"], 1)
        self.assertEqual(result["ambiguous_line_groups"], 1)

    def test_abstention_is_a_miss_not_a_false_target(self):
        result = compare_call_sites([edge(4, "a")], {"call_edges": [edge(4, "d", "undetermined")]})
        self.assertEqual(result["missed"], 1)
        self.assertEqual(result["false_in_tree"], 0)
        self.assertIsNone(result["precision"])

    def test_unreviewed_sites_do_not_claim_precision(self):
        result = compare_call_sites([edge(4, "a")], {"call_edges": [edge(4, "a"), edge(9, "b")]})
        self.assertEqual(result["unjudged_calls"], 1)
        self.assertEqual(result["precision_scope"], "manifest_sites_only")

    def test_swapped_targets_on_one_line_are_both_wrong(self):
        expected = [dict(edge(4, "a"), column=1), dict(edge(4, "b"), column=20)]
        answers = [dict(edge(4, "b"), column=1), dict(edge(4, "a"), column=20)]
        result = compare_call_sites(expected, {"call_edges": answers})
        self.assertEqual(result["correct"], 0)
        self.assertEqual(result["false_in_tree"], 2)
        self.assertEqual(result["missed"], 2)
        self.assertEqual(result["ambiguous_line_groups"], 0)

    def test_missing_column_cannot_pay_for_an_exact_site(self):
        result = compare_call_sites([dict(edge(4, "a"), column=1)],
                                    {"call_edges": [edge(4, "a")]})
        self.assertEqual(result["correct"], 0)
        self.assertEqual(result["missed"], 1)
        self.assertEqual(result["unjudged_calls"], 1)

    def test_legacy_manifest_accepts_new_reports_but_stays_ambiguous(self):
        result = compare_call_sites([edge(4, "a"), edge(4, "b")], {"call_edges": [
            dict(edge(4, "a"), column=1), dict(edge(4, "b"), column=20)]})
        self.assertEqual(result["correct"], 2)
        self.assertEqual(result["ambiguous_line_groups"], 1)

    def test_overlapping_exact_and_legacy_expectations_are_rejected(self):
        with self.assertRaisesRegex(ValueError, "overlap"):
            compare_call_sites([edge(4, "a"), dict(edge(4, "b"), column=20)],
                               {"call_edges": []})


if __name__ == "__main__":
    unittest.main()
