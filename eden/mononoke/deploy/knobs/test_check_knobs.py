# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""Tests for check_knobs.py: `python3 -m unittest` in this directory."""

import json
import tempfile
import unittest
from pathlib import Path

import check_knobs


def scan(files, **kwargs):
    with tempfile.TemporaryDirectory() as root:
        root = Path(root)
        (root / "Cargo.toml").write_text("")
        for name, source in files.items():
            path = root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(source)
        return check_knobs.scan([root], **kwargs)


def types(found):
    return {name: knob.types() for name, knob in found.knobs.items()}


class Tokens(unittest.TestCase):
    def test_comments_and_strings(self):
        tokens = check_knobs.tokenize(
            r'''
            // "a/b:line_comment"
            /* "a/b:block" /* nested */ still comment */
            let c = '"'; let l: &'static str = "a/b:real";
            let raw = r#"quote " inside "a/b:not_whole" "#;
            let bytes = b"a/b:bytes";
            let cont = "a/b:\
                        continued";
            '''
        )
        strings = [t.text for t in tokens if t.kind == "str"]
        self.assertEqual(
            strings,
            ["a/b:real", 'quote " inside "a/b:not_whole" ', "a/b:bytes", "a/b:continued"],
        )

    def test_line_numbers(self):
        tokens = check_knobs.tokenize('fn f() {\n    /* a\n b */\n    "x/y:z"\n}\n')
        self.assertEqual([t.line for t in tokens if t.kind == "str"], [4])


class Reads(unittest.TestCase):
    def test_literal_calls_give_the_type(self):
        found = scan(
            {
                "src/lib.rs": """
                fn f() {
                    justknobs::eval("a/b:flag", None, None);
                    justknobs::get("a/b:number", None);
                    let n = justknobs::get_as::<u64>(
                        "a/b:sized",
                        Some(repo),
                    );
                }
                """
            }
        )
        self.assertEqual(
            types(found), {"a/b:flag": ["bool"], "a/b:number": ["int"], "a/b:sized": ["int"]}
        )
        self.assertEqual(found.knobs["a/b:sized"].reads[0][0].int_type, "u64")
        self.assertEqual(found.dynamic, [])

    def test_constants_resolve_in_file_crate_and_tree(self):
        found = scan(
            {
                "one/Cargo.toml": "",
                "one/src/lib.rs": """
                pub const SHARED: &str = "a/b:shared";
                const LOCAL: &'static str = "a/b:local";
                fn f() -> bool { justknobs::eval(LOCAL, None, None) }
                """,
                "one/src/other.rs": "fn g() -> i64 { justknobs::get(crate::SHARED, None) }",
                "two/Cargo.toml": "",
                "two/src/lib.rs": "fn h() -> i64 { justknobs::get(one::SHARED, None) }",
            }
        )
        self.assertEqual(types(found), {"a/b:local": ["bool"], "a/b:shared": ["int"]})
        self.assertEqual(found.dynamic, [])

    def test_local_bound_to_literals(self):
        found = scan(
            {
                "src/lib.rs": """
                fn f(multi: bool) -> bool {
                    let knob = match multi {
                        true => "a/b:multi",
                        false => "a/b:single",
                    };
                    let key = id.to_string();
                    justknobs::eval(knob, Some(&key), Some(&key))
                }
                """
            }
        )
        self.assertEqual(types(found), {"a/b:multi": ["bool"], "a/b:single": ["bool"]})
        self.assertEqual(found.dynamic, [])

    def test_names_follow_wrapper_functions(self):
        found = scan(
            {
                "src/lib.rs": """
                const SWITCH: &str = "a/b:switch";
                pub fn on(repo: &str, switch: &'static str) -> bool {
                    justknobs::eval(switch, None, Some(repo))
                }
                impl Stage {
                    pub fn limit(self, repo: &str, knob: &str) -> u64 {
                        justknobs::get_as::<u64>(knob, Some(repo))
                    }
                    fn outer(self, repo: &str, name: &str) -> u64 { self.limit(repo, name) }
                }
                fn callers(stage: Stage) {
                    on("repo", SWITCH);
                    stage.limit("repo", "a/b:limit");
                    stage.outer("repo", "a/b:through_two");
                }
                """
            }
        )
        self.assertEqual(
            types(found),
            {"a/b:switch": ["bool"], "a/b:limit": ["int"], "a/b:through_two": ["int"]},
        )
        self.assertEqual(found.dynamic, [])

    def test_unresolved_names_are_reported(self):
        found = scan(
            {
                "src/lib.rs": """
                fn f(config: &Config) -> bool {
                    let name = config.jk_name.as_str();
                    justknobs::eval(name, None, None)
                }
                fn g() -> bool { justknobs::eval(&format!("a/b:{}_on", kind()), None, None) }
                """
            }
        )
        self.assertEqual(len(found.dynamic), 2)
        self.assertEqual([text for _, text in found.templates], ["a/b:{}_on"])

    def test_other_literals_must_exist_and_take_the_files_type(self):
        found = scan(
            {
                "src/table.rs": 'pub const CONTROLS: [&str; 2] = ["a/b:one", "a/b:two"];',
                "src/lib.rs": """
                struct Row { knob: &'static str }
                const ROW: Row = Row { knob: "a/b:in_struct" };
                fn f(row: &Row) -> bool { justknobs::eval(row.knob, None, None) }
                """,
            }
        )
        self.assertEqual(found.knobs["a/b:one"].types(), [])
        self.assertEqual(found.knobs["a/b:in_struct"].types(), ["bool"])
        self.assertEqual(len(found.dynamic), 1)

    def test_facade_functions_are_not_reads(self):
        found = scan(
            {
                "src/lib.rs": """
                pub fn eval(name: &str, hash: Option<&str>, switch: Option<&str>) -> bool {
                    justknobs_stub::eval(name, hash, switch).unwrap()
                }
                """
            }
        )
        self.assertEqual(found.dynamic, [])
        self.assertEqual(found.knobs, {})


class Skipped(unittest.TestCase):
    SOURCE = {
        "src/lib.rs": """
        fn live() -> bool { justknobs::eval("a/b:live", None, None) }

        #[cfg(fbcode_build)]
        mod facebook;

        #[cfg(fbcode_build)]
        fn internal() -> bool { justknobs::eval("a/b:internal_fn", None, None) }

        #[cfg(not(fbcode_build))]
        fn oss() -> bool { justknobs::eval("a/b:oss_fn", None, None) }

        #[cfg(test)]
        mod tests;

        #[cfg(test)]
        #[allow(unused)]
        mod inline_tests {
            fn t() { justknobs::eval("a/b:in_test_mod", None, None); }
        }

        #[mononoke::test]
        fn a_test() { justknobs::eval("a/b:in_test_fn", None, None); }

        fn after() -> i64 { justknobs::get("a/b:after", None) }
        """,
        "src/facebook.rs": 'fn f() -> bool { justknobs::eval("a/b:internal_file", None, None) }',
        "src/tests.rs": 'fn t() { justknobs::eval("a/b:test_file", None, None); }',
        "tests/it.rs": 'fn t() { justknobs::eval("a/b:tests_dir", None, None); }',
    }

    def test_test_code_is_skipped(self):
        found = scan(self.SOURCE)
        self.assertEqual(
            sorted(found.knobs),
            ["a/b:after", "a/b:internal_file", "a/b:internal_fn", "a/b:live", "a/b:oss_fn"],
        )
        self.assertTrue(found.knobs["a/b:internal_file"].fbcode_only())
        self.assertTrue(found.knobs["a/b:internal_fn"].fbcode_only())
        self.assertFalse(found.knobs["a/b:oss_fn"].fbcode_only())

    def test_oss_only_skips_internal_code(self):
        found = scan(self.SOURCE, oss_only=True)
        self.assertEqual(sorted(found.knobs), ["a/b:after", "a/b:live", "a/b:oss_fn"])

    def test_include_tests(self):
        found = scan(self.SOURCE, include_tests=True)
        self.assertIn("a/b:in_test_mod", found.knobs)
        self.assertIn("a/b:tests_dir", found.knobs)


class Check(unittest.TestCase):
    def run_check(self, source, knobs, review=None, baseline=None):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            (root / "Cargo.toml").write_text("")
            (root / "lib.rs").write_text(source)
            (root / "knobs.json").write_text(json.dumps(knobs))
            (root / "review.json").write_text(json.dumps(review or {}))
            argv = [
                "--source", str(root),
                "--knobs", str(root / "knobs.json"),
                "--review", str(root / "review.json"),
                "--json",
            ]
            if baseline is not None:
                (root / "baseline.json").write_text(json.dumps(baseline))
                argv += ["--baseline", str(root / "baseline.json")]
            import contextlib
            import io

            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                code = check_knobs.main(argv)
            return code, json.loads(out.getvalue())

    SOURCE = """
    fn f() {
        justknobs::eval("a/b:flag", None, None);
        justknobs::get_as::<u8>("a/b:small", None);
    }
    """

    def test_ok(self):
        code, result = self.run_check(
            self.SOURCE, {"bools": {"a/b:flag": False}, "ints": {"a/b:small": 3, "a/b:extra": 1}}
        )
        self.assertEqual(code, 0)
        self.assertEqual(result["unused"], ["a/b:extra"])

    def test_missing_wrong_type_and_range(self):
        code, result = self.run_check(self.SOURCE, {"bools": {}, "ints": {"a/b:flag": 1}})
        self.assertEqual(code, 1)
        self.assertEqual(list(result["missing"]), ["a/b:small"])
        self.assertEqual(result["wrong_type"]["a/b:flag"], {"file": "int", "read_as": ["bool"]})

        code, result = self.run_check(
            self.SOURCE, {"bools": {"a/b:flag": True}, "ints": {"a/b:small": 256}}
        )
        self.assertEqual(code, 1)
        self.assertEqual(result["out_of_range"], {"a/b:small": {"value": 256, "read_as": "u8"}})

    def test_bad_knob_files(self):
        for knobs in (
            {"bools": {"a/b:flag": 1}, "ints": {"a/b:small": 1}},
            {"bools": {"a/b:flag": True}, "ints": {"a/b:small": 1, "a/b:flag": 1}},
            {"bools": {"a/b:flag": True}, "ints": {"a/b:small": True}},
            {"bools": {"a/b:flag": True}, "ints": {"a/b:small": 1}, "strings": {}},
        ):
            code, result = self.run_check(self.SOURCE, knobs)
            self.assertEqual(code, 1, knobs)
            self.assertTrue(result["file_problems"] or result["wrong_type"], knobs)

    def test_dynamic_reads_need_review(self):
        source = "fn f(c: &C) -> bool { let n = c.name(); justknobs::eval(n, None, None) }"
        knobs = {"bools": {}, "ints": {}}
        code, result = self.run_check(source, knobs)
        self.assertEqual(code, 1)
        self.assertEqual(len(result["unresolved_reads"]), 1)
        code, _ = self.run_check(source, knobs, {"dynamic_reads": {"lib.rs": "from config"}})
        self.assertEqual(code, 0)
        code, _ = self.run_check(
            self.SOURCE,
            {"bools": {"a/b:flag": True}, "ints": {"a/b:small": 1}},
            {"dynamic_reads": {"gone.rs": "stale"}},
        )
        self.assertEqual(code, 1)

    def test_constraints_and_baseline(self):
        knobs = {"bools": {"a/b:flag": True}, "ints": {"a/b:small": 0}}
        review = {"constraints": {"a/b:small": {"min": 1, "why": "a rate"}}}
        code, result = self.run_check(self.SOURCE, knobs, review)
        self.assertEqual(code, 1)
        self.assertEqual(len(result["constraint_failures"]), 1)

        baseline = {"bools": {"a/b:flag": False, "a/b:new": True}, "ints": {"a/b:small": 9}}
        code, result = self.run_check(self.SOURCE, knobs, baseline=baseline)
        self.assertEqual(code, 1)
        self.assertEqual(len(result["baseline_failures"]), 1)
        self.assertIn("a/b:new", result["baseline_failures"][0])


if __name__ == "__main__":
    unittest.main()
