"""Tests of export_shape.py. Every export here is synthetic.

Run from the repository root: python3 -m unittest discover -s tools/export-shape
"""

import ast
import json
import os
import re
import stat
import subprocess
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
SCRIPT = HERE / "export_shape.py"
UUID_A = "0f0e0d0c-1111-4222-8333-444455556666"
UUID_B = "1f1e1d1c-1111-4222-8333-444455556667"

# Every private string of the fixtures contains one of these, in some letter case.
CANARIES = (
    "zanzibar",
    "quokka",
    "xylophone",
    UUID_A,
    UUID_B,
    "1712345678",
    "2024-03-04",
    "5550199",
    "a1b2c3d4e5f6",
)


def chatgpt_export():
    pasted = json.dumps(
        {"Zanzibar key": "quokka", "zanzibar_key": {"type": "quokka"}, "role": "zanzibar"}
    )
    node = {
        "id": UUID_A,
        "parent": None,
        "children": [UUID_B],
        "message": {
            "id": UUID_A,
            "author": {"role": "user", "name": None, "metadata": {}},
            "create_time": 1712345678.123,
            "status": "finished_successfully",
            "content": {
                "content_type": "text",
                "parts": ["Zanzibar text with a quokka", pasted, "[quokka, not JSON"],
            },
            "metadata": {
                "model_slug": "zanzibar-model",
                "attachments": [
                    {"id": "file-a1b2c3d4e5f6A1B2C3", "name": "Quokka.pdf", "mime_type": "image/png"}
                ],
                "zanzibar_counts": {"quokka": 1, "+1 5550199": 2, "2024-03-04": 3},
                "args": [{"type": "quokka", "status": "zanzibar"}],
            },
        },
    }
    odd = {
        "id": UUID_B,
        "message": {
            "author": {"role": "Zanzibar Quokka"},
            "status": UUID_B,
            "content": {"content_type": "quokka " * 20, "type": "a1b2c3d4e5f6a1b2c3d4"},
        },
        "children": [],
    }
    conversation = {
        "title": "Zanzibar trip",
        "create_time": 1712345678.5,
        "mapping": {UUID_A: node, UUID_B: odd, "quokka-root": {"id": "quokka-root"}},
        "quokka@xylophone.example": {"Zanzibar": ["quokka"]},
    }
    return {
        "conversations.json": json.dumps([conversation, {"title": None, "mapping": {}}]),
        "conversations-001.json": json.dumps([conversation]),
        "user.json": json.dumps(
            {"id": "user-a1b2c3d4e5f6A1B2C3D4", "email": "quokka@xylophone.example",
             "phone_number": "+15550199", "zanzibar": True}
        ),
        "chat.html": "<html><title>Zanzibar</title><script>var jsonData = ['quokka']</script></html>",
        "file-a1b2c3d4e5f6A1B2C3-Zanzibar plan.png": b"\x89PNG\r\n\x1a\nquokka",
        "Quokka notes/zanzibar.quokka": "xylophone",
        UUID_A + "/audio/zanzibar_quokka.json": '{"quokka": "zanzibar", "xylophone": [1, zanzibar',
        "zanzibar.json": "quokka is not JSON",
        "xylophone.json": b'{"title": "quokka \xff"}',
    }


def claude_export():
    message = {
        "uuid": UUID_A,
        "sender": "human",
        "text": "Quokka text",
        "created_at": "2024-03-04T05:06:07.123456Z",
        "content": [
            {"type": "text", "text": "Zanzibar", "citations": []},
            {
                "type": "tool_use",
                "name": "quokka_search",
                "input": {"type": "zanzibar", "Quokka": {"status": "xylophone"}, "query": "quokka"},
            },
            {
                "type": "tool_result",
                "content": [{"type": "text", "text": json.dumps([{"xylophone": json.dumps({"quokka": 1})}])}],
            },
        ],
        "attachments": [
            {"file_name": "Zanzibar.txt", "file_type": "txt", "extracted_content": "quokka"},
            {"file_name": "x", "file_type": "Quokka Type", "extracted_content": ""},
        ],
    }
    return {
        "conversations.json": json.dumps(
            [{"uuid": UUID_A, "name": "Zanzibar", "account": {"uuid": UUID_B}, "chat_messages": [message]}]
        ),
        "users.json": json.dumps(
            [{"uuid": UUID_B, "full_name": "Zanzibar Quokka", "email_address": "zanzibar@xylophone.example"}]
        ),
        "projects/" + UUID_A + ".json": json.dumps(
            {"uuid": UUID_A, "docs": [{"filename": "quokka.md", "content": "# zanzibar"}],
             "Quokka memories": {"xylophone": "zanzibar"}}
        ),
        "memories.json": '[{"conversations_memory": "zanzibar\\u0020quokka", "project_memories": {"'
        + UUID_A + '": "quokka"}}] zanzibar',
        "zanzibar-quokka/.xylophone": "quokka",
    }


class Case(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.tmp = Path(folder.name)

    def zip(self, files, name="export.zip"):
        path = self.tmp / name
        with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as archive:
            for entry, data in files.items():
                archive.writestr(entry, data)
        return path

    def folder(self, files):
        root = self.tmp / "input"
        for entry, data in files.items():
            path = root / entry
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data if isinstance(data, bytes) else data.encode())
        return root

    def run_script(self, *arguments):
        return subprocess.run(
            [sys.executable, "-I", str(SCRIPT), *map(str, arguments)],
            capture_output=True, text=True, timeout=120, cwd=self.tmp,
        )

    def shape(self, source, *arguments):
        output = self.tmp / "shape.json"
        result = self.run_script(source, "--output", output, *arguments)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.stdout = result.stdout
        self.printed = result.stdout + result.stderr
        self.text = output.read_text()
        return json.loads(self.text)

    def refused(self, source, *arguments):
        output = self.tmp / "refused.json"
        result = self.run_script(source, "--output", output, *arguments)
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertFalse(output.exists())
        self.assertNotIn("Traceback", result.stderr)
        self.assert_no_canary(result.stdout + result.stderr)
        return result.stderr

    def assert_no_canary(self, text):
        for canary in CANARIES:
            self.assertNotIn(canary, text.lower())

    def group(self, shape, pattern):
        found = [group for group in shape["files"] if group["pattern"] == pattern]
        self.assertEqual(len(found), 1, [group["pattern"] for group in shape["files"]])
        return found[0]

    def paths(self, shape, pattern):
        return {record["path"]: record for record in self.group(shape, pattern)["json"]["paths"]}


class NothingPrivateIsPrinted(Case):
    def test_chatgpt_zip_and_folder(self):
        for source in (self.zip(chatgpt_export()), self.folder(chatgpt_export())):
            with self.subTest(source=source.name):
                (self.tmp / "shape.json").unlink(missing_ok=True)
                self.shape(source)
                self.assert_no_canary(self.text + self.printed)

    def test_claude_zip_and_folder(self):
        for source in (self.zip(claude_export()), self.folder(claude_export())):
            with self.subTest(source=source.name):
                (self.tmp / "shape.json").unlink(missing_ok=True)
                self.shape(source)
                self.assert_no_canary(self.text + self.printed)

    def test_a_canary_in_every_single_position_of_a_document(self):
        """Replace each key and each string of both exports in turn."""

        def variants(value, canary):
            if isinstance(value, dict):
                for key in value:
                    # An identifier in place of `args` would make a tool argument look like a
                    # message, whose listed values are printed on purpose.
                    if not (canary == UUID_A and key in ("args", "input")):
                        yield {(canary if k == key else k): v for k, v in value.items()}
                    for changed in variants(value[key], canary):
                        yield {**value, key: changed}
            elif isinstance(value, list):
                for index, item in enumerate(value):
                    for changed in variants(item, canary):
                        yield value[:index] + [changed] + value[index + 1:]
            else:
                yield canary

        files = {}
        for provider in (chatgpt_export(), claude_export()):
            document = json.loads(provider["conversations.json"])
            for canary in ("Zanzibar Quokka", '{"Quokka": "Zanzibar"}', "ZANZIBAR", UUID_A):
                for variant in variants(document, canary):
                    files[f"conversations-{len(files)}.json"] = json.dumps(variant)
        self.assertGreater(len(files), 300)
        self.shape(self.zip(files))
        self.assert_no_canary(self.text + self.printed)

    def test_the_script_can_not_reach_the_network(self):
        tree = ast.parse(SCRIPT.read_text())
        imported = set()
        for item in ast.walk(tree):
            if isinstance(item, ast.Import):
                imported.update(alias.name for alias in item.names)
            elif isinstance(item, ast.ImportFrom):
                imported.add(item.module)
        self.assertLessEqual(
            imported,
            {"__future__", "argparse", "codecs", "collections", "functools", "json", "lzma", "os",
             "re", "stat", "sys", "zipfile", "zlib"},
        )


class StructureIsReported(Case):
    def test_types_counts_nulls_and_absence(self):
        shape = self.shape(self.zip({"conversations.json": json.dumps(
            [{"title": "a", "create_time": None}, {"title": None}, {"title": "b" * 100}]
        )}))
        paths = self.paths(shape, "conversations.json")
        self.assertEqual(paths["$"]["types"], {"array": 1})
        self.assertEqual(paths["$"]["array_length"], {"min": 3, "max": 3})
        self.assertEqual(paths["$[]"]["count"], 3)
        self.assertEqual(paths["$[].title"]["types"], {"null": 1, "string": 2})
        self.assertEqual(paths["$[].title"]["absent"], 0)
        self.assertEqual(paths["$[].title"]["string_length"], {"1-16": 1, "65-256": 1})
        self.assertEqual(paths["$[].create_time"]["absent"], 2)
        self.assertEqual(shape["max_depth"], 3)

    def test_dictionary_keys_collapse_and_their_values_merge(self):
        paths = self.paths(self.shape(self.zip(chatgpt_export())), "conversations.json")
        node = paths["$[].mapping.<uuid>"]
        self.assertEqual(node["count"], 2)
        self.assertEqual(node["keys_per_object"], {"min": 2, "max": 2})
        self.assertEqual(node["absent"], 1)
        self.assertIn("$[].mapping.<name withheld>.id", paths)
        self.assertIn("$[].<text>", paths)

    def test_vocabularies_print_only_listed_keys_and_plain_values(self):
        chatgpt = self.paths(self.shape(self.zip(chatgpt_export())), "conversations.json")
        self.assertEqual(
            chatgpt["$[].mapping.<uuid>.message.author.role"]["values"], {"user": 1, "other": 1})
        self.assertEqual(
            chatgpt["$[].mapping.<uuid>.message.status"]["values"],
            {"finished_successfully": 1, "other": 1})
        self.assertNotIn("values", chatgpt["$[].mapping.<uuid>.message.metadata.model_slug"])
        # Tool arguments are free text of the user, even under a listed key.
        self.assertEqual(
            chatgpt["$[].mapping.<uuid>.message.metadata.args[].type"]["values"], {"other": 1})
        (self.tmp / "shape.json").unlink()
        claude = self.paths(self.shape(self.zip(claude_export())), "conversations.json")
        self.assertEqual(
            claude["$[].chat_messages[].content[].type"]["values"],
            {"text": 1, "tool_result": 1, "tool_use": 1})
        self.assertEqual(
            claude["$[].chat_messages[].attachments[].file_type"]["values"], {"other": 1, "txt": 1})

    def test_a_listed_key_with_too_many_values_is_not_a_vocabulary(self):
        items = [{"type": "kind-" + chr(97 + i // 26) + chr(97 + i % 26)} for i in range(200)]
        paths = self.paths(self.shape(self.zip({"conversations.json": json.dumps(items)})),
                           "conversations.json")
        self.assertEqual(paths["$[].type"]["values"], {"other": 200})

    def test_formats_of_times_and_identifiers(self):
        items = {
            "uuid": UUID_A,
            "id": "file-a1b2c3d4e5f6A1B2C3",
            "create_time": 1712345678.25,
            "update_time": 1712345678,
            "timestamp": 1712345678000,
            "created_at": "2024-03-04T05:06:07.123456Z",
            "updated_at": "2024-03-04T05:06:07+00:00",
            "date": "2024-03-04",
            "url": "https://zanzibar.example/quokka",
            "asset_pointer": "file-service://file-a1b2c3d4e5f6",
            "email": "quokka@xylophone.example",
            "size": 12,
        }
        paths = self.paths(self.shape(self.zip({"user.json": json.dumps(items)})), "user.json")
        self.assertEqual(
            {path[2:]: record["formats"] for path, record in paths.items() if path != "$"},
            {
                "uuid": {"uuid": 1},
                "id": {"prefixed id": 1},
                "create_time": {"unix seconds with fraction": 1},
                "update_time": {"unix seconds": 1},
                "timestamp": {"unix milliseconds": 1},
                "created_at": {"ISO 8601 date-time, Z, 6 fraction digits": 1},
                "updated_at": {"ISO 8601 date-time, offset": 1},
                "date": {"ISO 8601 date": 1},
                "url": {"URI https": 1},
                "asset_pointer": {"URI file-service": 1},
                "email": {"email address": 1},
                "size": {"integer": 1},
            })
        self.assert_no_canary(self.text)

    def test_json_inside_a_string(self):
        paths = self.paths(self.shape(self.zip(
            {"user.json": json.dumps({"content": json.dumps({"id": 1, "Quokka": [True]})})})), "user.json")
        self.assertEqual(paths["$.content"]["formats"], {"JSON": 1})
        self.assertEqual(paths["$.content.<JSON in string>.id"]["types"], {"integer": 1})
        self.assertEqual(paths["$.content.<JSON in string>.<name withheld>[]"]["types"], {"boolean": 1})

    def test_file_names_become_patterns_and_kinds_come_from_the_bytes(self):
        shape = self.shape(self.zip({
            **chatgpt_export(),
            "file_a1b2c3d4e5f6a1b2c3d4.dat": b"\xff\xd8\xff\xe0quokka",
            "file_b1b2c3d4e5f6a1b2c3d5.dat": b"\xff\xd8\xff\xe0quokka" * 1000,
        }))
        patterns = {group["pattern"]: group for group in shape["files"]}
        self.assertEqual(set(patterns), {
            "conversations.json", "conversations-<number>.json", "user.json", "chat.html",
            "file-<id>-<text>.png", "<text>/<text>.<extension>", "<uuid>/audio/<text>.json",
            "<text>.json", "file_<id>.dat",
        })
        self.assertEqual(patterns["file_<id>.dat"]["files"], 2)
        self.assertEqual(patterns["file_<id>.dat"]["kinds"], {"jpeg": 2})
        self.assertEqual(patterns["file_<id>.dat"]["sizes"], {"under 1 KiB": 1, "1-64 KiB": 1})

    def test_invalid_json_is_reported_with_the_part_before_the_error(self):
        shape = self.shape(self.zip(chatgpt_export()))
        broken = self.group(shape, "<uuid>/audio/<text>.json")
        self.assertEqual(broken["problems"], {"invalid JSON": 1})
        self.assertEqual(self.group(shape, "<text>.json")["problems"],
                         {"invalid JSON": 1, "not UTF-8": 1})
        self.assertIn("could not be read completely", self.printed)

    def test_json_lines(self):
        shape = self.shape(self.zip({"messages.jsonl": '{"id": 1}\n{"id": 2}\n'}))
        group = self.group(shape, "messages.jsonl")
        self.assertEqual(group["json"]["documents"], 2)
        self.assertNotIn("problems", group)

    def test_an_allowed_key_is_printed_and_recorded(self):
        source = self.zip({"user.json": '{"vendorfield": 1, "otherfield": 2}'})
        shape = self.shape(source, "--allow-key", "vendorfield")
        self.assertIn("$.vendorfield", self.paths(shape, "user.json"))
        self.assertNotIn("otherfield", self.text)
        self.assertEqual(shape["allowed_keys"], ["vendorfield"])

    def test_the_parser_agrees_with_the_json_module(self):
        valid = ['""', "0", "-0.5e+10", "true", "[]", "{}", ' [1 , {"id":[ ]}] ', '"\\u00e9\\n\\""',
                 '"\\ud83d\\ude00"', '{"a":{"b":[null,false]}}']
        invalid = ["", "01", "1.", "+1", "tru", "[1,]", "[,1]", '{"a"}', '{"a":1,}', "{1:2}", '"\\x"',
                   '"a\nb"', "[1 2]", "[1}", '"open', "[", '{"a":', "NaN", "1e", "-", "]"]
        for text, problem in [(t, False) for t in valid] + [(t, True) for t in invalid]:
            with self.subTest(text=text):
                (self.tmp / "shape.json").unlink(missing_ok=True)
                shape = self.shape(self.zip({"user.json": text}))
                self.assertEqual("problems" in self.group(shape, "user.json"), problem)

    def test_values_that_cross_a_read_boundary(self):
        # The padding moves each token across the boundary of the first read block.
        token = '"title": "\\u00e9 é😀", "create_time": 1712345678.25, "role": "user"}]'
        block = 1 << 16
        files = {}
        for shift in range(0, len(token.encode()) + 2):
            files[f"conversations-{shift}.json"] = "[{" + " " * (block - 2 - shift) + token
        shape = self.shape(self.zip(files))
        group = self.group(shape, "conversations-<number>.json")
        self.assertNotIn("problems", group)
        paths = self.paths(shape, "conversations-<number>.json")
        count = len(files)
        self.assertEqual(paths["$[].role"]["values"], {"user": count})
        self.assertEqual(paths["$[].title"]["string_length"], {"1-16": count})
        self.assertEqual(paths["$[].create_time"]["formats"], {"unix seconds with fraction": count})


class LimitsHold(Case):
    def test_unsafe_zip_paths_are_refused(self):
        for name in ("../zanzibar.json", "/zanzibar.json", "a/../../zanzibar", "C:/zanzibar.json",
                     "a\\..\\zanzibar.json", "a//zanzibar.json", "./zanzibar.json"):
            with self.subTest(name=name):
                source = self.zip({"conversations.json": "[]", name: "[]"})
                self.assertIn("unsafe path", self.refused(source))

    def test_a_link_in_a_zip_is_refused(self):
        path = self.tmp / "link.zip"
        with zipfile.ZipFile(path, "w") as archive:
            link = zipfile.ZipInfo("zanzibar")
            link.create_system = 3
            link.external_attr = (stat.S_IFLNK | 0o777) << 16
            archive.writestr(link, "/etc/passwd")
        self.assertIn("link", self.refused(path))

    def test_a_link_in_a_folder_is_not_followed(self):
        outside = self.tmp / "outside"
        outside.mkdir()
        (outside / "conversations.json").write_text('{"title": 1}')
        source = self.folder({"user.json": "{}"})
        os.symlink(outside, source / "projects")
        os.symlink(outside / "conversations.json", source / "conversations.json")
        shape = self.shape(source)
        self.assertEqual(self.group(shape, "conversations.json")["problems"], {"link, not followed": 1})
        self.assertNotIn("title", self.text)

    def test_unreadable_input_gives_a_clear_message(self):
        self.assertIn("does not exist", self.refused(self.tmp / "zanzibar.zip"))
        broken = self.tmp / "quokka.zip"
        broken.write_bytes(b"PK\x03\x04 quokka")
        self.assertIn("not a readable ZIP", self.refused(broken))
        (self.tmp / "empty").mkdir()
        self.assertIn("no files", self.refused(self.tmp / "empty"))

    def test_a_damaged_or_encrypted_entry_does_not_stop_the_rest(self):
        path = self.zip({"user.json": "{}", "projects.json": '["quokka"]'})
        data = bytearray(path.read_bytes())
        for signature, offset in ((b"PK\x03\x04", 6), (b"PK\x01\x02", 8)):
            data[data.rfind(signature) + offset] |= 1
        path.write_bytes(data)
        shape = self.shape(path)
        self.assertEqual(self.group(shape, "projects.json")["problems"], {"can not be read": 1})
        self.assertIn("json", self.group(shape, "user.json"))

    def test_an_existing_output_is_kept(self):
        source = self.zip({"user.json": "{}"})
        output = self.tmp / "kept.json"
        output.write_text("mine")
        result = self.run_script(source, "--output", output)
        self.assertEqual(result.returncode, 2)
        self.assertIn("already exists", result.stderr)
        self.assertEqual(output.read_text(), "mine")

    def test_output_stays_small_for_a_huge_schema(self):
        words = ["message", "content", "id", "type", "user", "time", "status", "name", "file", "url"]
        keys = ["_".join((a, b, c, d)) for a in words for b in words for c in words for d in words]
        nested = {key: {other: 1 for other in keys[:200]} for key in keys[:200]}
        shape = self.shape(self.zip({"user.json": json.dumps(nested), "chat.json": json.dumps(
            {key: 1 for key in keys})}))
        self.assertLess(len(self.text), 8 << 20)
        self.assertGreater(shape["paths_not_shown"], 0)

    def test_deep_nesting_is_bounded(self):
        shape = self.shape(self.zip({"user.json": "[" * 5000 + "]" * 5000, "chat.json": "[" * 200000}))
        self.assertNotIn("problems", self.group(shape, "user.json"))
        self.assertEqual(self.group(shape, "chat.json")["problems"], {"nested too deeply": 1})

    @unittest.skipUnless(sys.platform == "linux", "ru_maxrss has another unit elsewhere")
    def test_memory_does_not_grow_with_the_file(self):
        path = self.tmp / "big.zip"
        item = json.dumps({"title": "quokka", "mapping": {UUID_A: {"id": UUID_A}}, "text": "z" * 2000})
        with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as archive:
            with archive.open("conversations.json", "w") as entry:
                entry.write(b"[")
                for _ in range(60):
                    entry.write((",".join([item] * 1000) + ",").encode())
                entry.write(b'{"title": "' + b"z" * (40 << 20) + b'"}]')
        code = (
            "import resource, subprocess, sys\n"
            "subprocess.run(sys.argv[1:], check=True, stdout=subprocess.DEVNULL)\n"
            "print(resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss)\n"
        )
        result = subprocess.run(
            [sys.executable, "-c", code, sys.executable, "-I", str(SCRIPT), str(path),
             "--output", str(self.tmp / "big.json")],
            capture_output=True, text=True, timeout=300)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLess(int(result.stdout), 64 * 1024, "KiB for a document of 160 MiB")


class TheOwnerCanCheck(Case):
    def test_the_summary_tells_the_owner_to_read_first(self):
        self.shape(self.zip(chatgpt_export()))
        last = self.stdout.strip().splitlines()[-1]
        self.assertRegex(last, r"^Read .*before you share it")

    def test_the_document_lists_exactly_the_vocabulary_keys(self):
        tree = ast.parse(SCRIPT.read_text())
        lists = {
            item.targets[0].id: set(ast.literal_eval(item.value.args[0]))
            for item in tree.body
            if isinstance(item, ast.Assign) and item.targets[0].id in ("VOCABULARY_KEYS", "FREE_FORM_KEYS")
        }
        text = (HERE / "README.md").read_text()
        for name, keys in lists.items():
            with self.subTest(name=name):
                block = re.search(f"<!-- {name} -->\n(.*?)\n\n", text, re.S).group(1)
                self.assertEqual(set(re.findall(r"`([a-z_]+)`", block)), keys)
        self.assertEqual(len(lists), 2)


if __name__ == "__main__":
    unittest.main()
