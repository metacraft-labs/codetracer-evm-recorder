"""Refuse a `nix derivation show` document that repeats a member name in one object.

`json.loads` keeps the last of two members with the same name, so a document
with a second `version` or `outputs` member decoded to a shape that passes
`selected_derivation_body` whenever its last member fits: the shape checks
never saw the first one. The hook factory decodes the output with
`decode_derivation_show`, which refuses a repeated member at every nesting
level, before any key set is compared, and names the member and the path of
the object that repeats it.

Each case below is one of the captured outputs in
tests/fixtures/nix-derivation-show/ (see tests/test_derivation_show_schemas.py)
with one member inserted ahead of the member it repeats, so the original,
fitting member is the last one; an object that has no such member gets it
twice.
"""
from __future__ import annotations
import ast
import importlib.util
import inspect
import json
from pathlib import Path
import re
import textwrap
import unittest

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("repro_hook_factory", ROOT / "tools/repro_hook_factory.py")
if SPEC is None or SPEC.loader is None:
    raise RuntimeError("missing actual hook factory module")
FACTORY = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(FACTORY)

FIXTURES = ROOT / "tests/fixtures/nix-derivation-show"
DRV = Path("/nix/store/65vywkryknxdjvp3xipy47ykz303y5my-reprobuild-0.2.5.drv")
# Every captured output, so a capture added to the directory is covered here too.
VERSIONS = tuple(sorted(p.name[len("nix-") : -len(".json")] for p in FIXTURES.glob("nix-*.json")))
if not VERSIONS:
    raise RuntimeError("no captured `nix derivation show` outputs in " + str(FIXTURES))


def capture_text(version: str) -> str:
    return (FIXTURES / f"nix-{version}.json").read_text()


def insert_after(text: str, pattern: str, member: str) -> str:
    """Insert `member,` right after the `{` that `pattern` ends with."""
    match = re.search(pattern, text)
    if match is None:
        raise AssertionError("fixture has no " + pattern)
    return text[: match.end()] + member + "," + text[match.end() :]


def body_name(text: str) -> str:
    decoded = json.loads(text)
    entries = decoded["derivations"] if "derivations" in decoded else decoded
    (name,) = entries
    return name


def body_path(text: str) -> str:
    """The object path the factory reports for the derivation body."""
    decoded = json.loads(text)
    name = body_name(text)
    prefix = '$["derivations"]' if "derivations" in decoded else "$"
    return prefix + "[" + json.dumps(name) + "]"


def body_open(text: str) -> str:
    return re.escape(json.dumps(body_name(text))) + r"\s*:\s*\{"


def repeated_member(text: str, open_pattern: str, member: str, value: str, present: bool) -> str:
    """Repeat `member` in the object `open_pattern` opens, ahead of the original."""
    edited = insert_after(text, open_pattern, json.dumps(member) + ":" + value)
    # An object without the member gets it twice, so it is repeated all the same.
    return edited if present else insert_after(edited, open_pattern, json.dumps(member) + ":" + value)


def cases():
    """(nix, where, edited text, member, object path, original member is kept last)."""
    stray_outputs = '{"out":{"path":"/nix/store/00000000000000000000000000000000-other"}}'
    for version in VERSIONS:
        text = capture_text(version)
        decoded = json.loads(text)
        body = decoded["derivations"][body_name(text)] if "derivations" in decoded else decoded[body_name(text)]
        top = "version" in decoded
        yield version, "top-level version", repeated_member(text, r"^\s*\{", "version", "3", top), "version", "$", top
        kept = "version" in body
        yield version, "body version", repeated_member(text, body_open(text), "version", "3", kept), "version", body_path(text), kept
        yield version, "body outputs", repeated_member(text, body_open(text), "outputs", stray_outputs, True), "outputs", body_path(text), True


class DerivationShowDuplicates(unittest.TestCase):
    def test_unedited_captures_are_decoded_and_accepted(self) -> None:
        for version in VERSIONS:
            with self.subTest(nix=version):
                text = capture_text(version)
                decoded = FACTORY.decode_derivation_show(text)
                self.assertEqual(decoded, json.loads(text))
                FACTORY.selected_derivation_body(decoded, DRV)

    def test_a_repeated_member_is_refused_naming_it_and_its_object(self) -> None:
        for version, where, text, member, path, _ in cases():
            with self.subTest(nix=version, case=where):
                with self.assertRaises(RuntimeError) as raised:
                    FACTORY.decode_derivation_show(text)
                message = str(raised.exception)
                self.assertIn("repeats member " + json.dumps(member), message)
                self.assertIn("in object " + path, message)

    def test_a_repeated_member_in_a_nested_object_is_refused(self) -> None:
        text = capture_text("2.34.7")
        edited = insert_after(text, r'"outputs"\s*:\s*\{"out"\s*:\s*\{', '"path":"x"')
        with self.assertRaises(RuntimeError) as raised:
            FACTORY.decode_derivation_show(edited)
        self.assertIn('repeats member "path" in object ' + body_path(text) + '["outputs"]["out"]', str(raised.exception))
        inside_list = '{"a":[{"b":1,"b":2}]}'
        with self.assertRaises(RuntimeError) as raised:
            FACTORY.decode_derivation_show(inside_list)
        self.assertIn('repeats member "b" in object $["a"][0]', str(raised.exception))

    def test_the_last_member_alone_would_pass_the_shape_checks(self) -> None:
        # Why the decode itself must refuse: where the original member is the
        # last one, json.loads hands on a shape the checks accept.
        for version, where, text, _, _, kept_last in cases():
            if kept_last:
                with self.subTest(nix=version, case=where):
                    FACTORY.selected_derivation_body(json.loads(text), DRV)

    def test_the_factory_decodes_derivation_show_with_the_refusing_decoder(self) -> None:
        tree = ast.parse(textwrap.dedent(inspect.getsource(FACTORY.SelectedFactory.__init__)))

        def called(node, name):
            return isinstance(node, ast.Call) and isinstance(node.func, ast.Name) and node.func.id == name

        def is_show(node):
            words = [e.value for e in getattr(node.args[0], "elts", []) if isinstance(e, ast.Constant)]
            return words[:2] == ["derivation", "show"]

        shows = [node for node in ast.walk(tree) if called(node, "terminal") and is_show(node)]
        self.assertEqual(len(shows), 1)
        # What carries the printed document: the call itself, or the one name it is assigned to.
        carriers = [ast.dump(shows[0])]
        for node in ast.walk(tree):
            if isinstance(node, ast.Assign) and node.value is shows[0]:
                (target,) = node.targets
                carriers.append(ast.dump(ast.Name(id=target.id, ctx=ast.Load())))
        decoded_by = [
            ast.unparse(node.func)
            for node in ast.walk(tree)
            if isinstance(node, ast.Call) and node is not shows[0] and any(ast.dump(arg) in carriers for arg in node.args)
        ]
        self.assertEqual(decoded_by, ["decode_derivation_show"], "`nix derivation show` output must be decoded only by decode_derivation_show")


if __name__ == "__main__":
    unittest.main()
