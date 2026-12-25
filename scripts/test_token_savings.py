"""Exercise the offline benchmark through its stdin/stdout interface."""
import json
from pathlib import Path
import subprocess
import sys
import unittest


def benchmark(text):
    return subprocess.run(
        [sys.executable, str(Path(__file__).with_name("token_savings.py"))],
        input=text, capture_output=True, text=True, check=False,
    )


class SavingsTest(unittest.TestCase):
    def test_counts_both_sides_and_each_recall_without_exposing_text(self):
        rows = [
            {"raw": "abcdefgh", "kept": "a", "recalls": ["a", "b"]},
            {"raw": "中文", "kept": ""},
        ]
        result = benchmark("\n".join(map(json.dumps, rows)))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("abcdefgh", result.stdout)
        first, second = map(json.loads, result.stdout.splitlines())
        self.assertEqual(first["bytes_div_4"], {"raw": 2, "kept": 1, "recall": 2, "net": -1})
        self.assertEqual(second["bytes_div_4"]["net"], 2)
        self.assertEqual(first["o200k_base"], {"raw": 1, "kept": 1, "recall": 2, "net": -2})
        self.assertEqual(second["o200k_base"]["net"], 1)

    def test_bad_input_names_the_line_without_echoing_the_payload(self):
        for invalid in ('"private"', '{"raw":"private","kept":"","recalls":"x"}', 'private'):
            result = benchmark('{"raw":"","kept":""}\n' + invalid)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("line 2", result.stderr)
            self.assertNotIn("private", result.stderr)


if __name__ == "__main__":
    unittest.main()
