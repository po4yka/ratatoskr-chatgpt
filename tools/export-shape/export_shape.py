#!/usr/bin/env python3
"""Describe the structure of a ChatGPT or Claude export without its content.

Usage: python3 -I export_shape.py EXPORT.zip --output shape.json

The script reads a ZIP or a folder, extracts nothing, opens no network connection, and writes one
JSON file. README.md beside this file says what that file holds and what to check in it.

The rule for every string that comes from the export: it is never written. It selects a class from a
fixed set, or it equals a name that this file already contains. The one exception is the value of a
key in VOCABULARY_KEYS, see `Node.vocabulary_value`.
"""

from __future__ import annotations

import argparse
import codecs
import collections
import functools
import json
import lzma
import os
import re
import stat
import sys
import zipfile
import zlib

# The only keys whose values are printed, and only when the value matches VOCABULARY_VALUE, is no
# identifier, and does not stand below one of FREE_FORM_KEYS. README.md repeats both lists.
VOCABULARY_KEYS = frozenset([
    "channel", "content_type", "file_type", "gizmo_type", "media_type", "message_type", "mime_type",
    "reasoning_status", "role", "sender", "status", "textdoc_type", "type",
])
VOCABULARY_VALUE = re.compile(r"[a-z0-9_./-]{1,40}")
# Below these keys, below a placeholder other than <uuid> and <id>, and in JSON inside a string, the
# person or a tool chose the fields, so no value is printed there.
FREE_FORM_KEYS = frozenset([
    "args", "arguments", "input", "kwargs", "output", "parameters", "params", "result",
    "structured_content",
])

# A key is printed only when each of its words is here. A key with any other word becomes a
# placeholder. The words are general schema words: add no name, no place and no topic.
KEY_WORDS = frozenset("""
    about absolute access account accounts action actions active added aggregate alt always annotation
    annotations anonymous answer api app approval approvals archived args arguments artifact artifacts
    aspect asset assets assistant async at attachment attachments attribution attributions audio author
    authors auto available avatar base64 beta birth blob block blocked blocks body bool branch bytes call
    calls canvas category cell channel char character chat chatgpt chats child children chunk chunks
    citation citations cite cited client code codec collection color command comment comments commands
    comparison complete completed completion config connector connectors container content contents
    context conversation conversations count counts create created creator crop current custom cut cutoff
    dalle data date datetime day debug decoding default delete deleted deletion delta description design
    detail details developer dict digest direct disabled display do doc docs document documents domain
    done draft duration edit edited editable effort email embed emoji enabled encoding end entity entries
    entry error errors evaluation event events exception execute execution expires expiry export
    expression external extra extracted extension favicon feature features feedback fetch fetched field
    fields file filename files final finish finished flag flags folder format fovea fps frame frames from
    full gen generated generation gizmo gizmos group groups has hash header height hidden history host
    html icon id identifier ids image images in inactive index info initiator inline input instruction
    instructions integration internal invoked is item items job json jupyter kernel key keys kind label
    language last left length level library line lines link links list locale location mapping markdown
    match matched max mcp media member members memories memory message messages meta metadata metrics
    mime min mode model moderation modified ms name namespace network new next no node nodes not number
    object of off offset offsets on op operation option optional options order organization origin
    original output owner page pages parameters params parent part parts path pause payload percent
    permission permissions phone picture pinned pixel plan plugin plugins plus pointer pointers position
    preview previous private product profile progress project projects prompt prompts properties provider
    public published query queries quote rank rating raw read reason reasoning recipient recipients ref
    reference references refs region regenerate remember remote render reply request requested requests
    resolution resource resources response responses result results revision rewrite right role root rows
    run safe sandbox scope scopes score search sec seconds seed selected selection sender sequence serial
    serialization server session set settings sha256 share shared shape signature size slug snippet source
    sources span spoken stamp star starred start started starter state status step steps stop stopped
    storage stream streaming string structured study style subtitle success suggestion suggestions sugar
    summaries summary symbol system table tag tags task tasks template temporary text textdoc theme
    thinking thought thoughts thread thumbnail time timed timeout timestamp timestamps timezone title to
    token tokens tool tools total transcript transcription transcriptions treatment triggered truncated
    turn turns type types undo unread update updated updates upload uploaded uri url urls usage use used
    user users utf8 uuid value values variant verified verification version versions video view visibility
    visible visually voice weight width word words workspace year
""".split())
NAME_WORDS = frozenset("""
    account artifacts assets audio canvas chat chats comparisons conversation conversations dalle data
    design export feedback file files generations image images library manifest memories memory message
    messages metadata model project projects settings shared tasks user users video voice
""".split())
KINDS = {
    "json": "json", "jsonl": "json", "ndjson": "json", "html": "html", "htm": "html", "txt": "text",
    "md": "text", "csv": "text", "xml": "text", "svg": "svg", "pdf": "pdf", "png": "png",
    "jpg": "jpeg", "jpeg": "jpeg", "webp": "webp", "gif": "gif", "heic": "heic", "wav": "wav",
    "mp3": "mp3", "m4a": "mp4", "mp4": "mp4", "webm": "webm", "ogg": "ogg", "zip": "zip",
    "docx": "office", "xlsx": "office", "pptx": "office", "dat": "unknown", "bin": "unknown",
}
MAGIC = (
    (b"\x89PNG\r\n\x1a\n", "png"), (b"\xff\xd8\xff", "jpeg"), (b"GIF8", "gif"), (b"%PDF-", "pdf"),
    (b"OggS", "ogg"), (b"ID3", "mp3"), (b"\x1aE\xdf\xa3", "webm"),
)
URI_SCHEMES = frozenset(["http", "https", "data", "file", "file-service", "sediment", "sandbox", "mailto"])

READ_BLOCK = 1 << 16
MAX_FILES = 200_000
MAX_READ_BYTES = 64 << 30     # of JSON after decompression, in one run
MAX_KEPT_STRING = 1 << 20     # characters of one string held in memory
MAX_NESTING = 10_000          # containers that are open at once
MAX_PATH_DEPTH = 32           # levels that are described
MAX_JSON_IN_STRING = 3        # levels of JSON inside a string
MAX_NODES = 20_000            # described paths in one run
MAX_CHILDREN = 500            # described keys of one object
MAX_VOCABULARY = 40           # values of one path; more is no vocabulary
MAX_GROUPS = 500              # file name patterns
MAX_NAME_PARTS = 8
MAX_OUTPUT_PATH_BYTES = 6 << 20

UUID = re.compile(r"[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}")
HEX = re.compile(r"(?=[a-f]*[0-9])[0-9a-f]{12,128}|(?=[A-F]*[0-9])[0-9A-F]{12,128}")
PREFIXED_ID = re.compile(r"[A-Za-z]{1,16}[-_](?=[A-Za-z_-]*[0-9])[A-Za-z0-9_-]{12,128}")
ISO_DATE = re.compile(r"[0-9]{4}-[0-9]{2}-[0-9]{2}")
ISO_TIME = re.compile(
    r"[0-9]{4}-[0-9]{2}-[0-9]{2}[T ][0-9]{2}:[0-9]{2}(?::[0-9]{2}(?:\.([0-9]{1,9}))?)?"
    r"(Z|[+-][0-9]{2}:?[0-9]{2})?"
)
DIGITS = re.compile(r"[0-9]{1,40}")
URI = re.compile(r"([a-z][a-z0-9+.-]{0,30}):(?://)?\S+")
EMAIL = re.compile(r"[^@\s]{1,64}@[^@\s]{1,255}\.[^@\s.]{2,63}")
KEY_SHAPE = re.compile(r"_{0,2}[A-Za-z][A-Za-z0-9]*(?:[_-][A-Za-z0-9]+)*_?")
KEY_WORD = re.compile(r"[A-Z]?[a-z][a-z0-9]*|[A-Z]+(?![a-z])|[0-9]+")

SPACE = re.compile(r"[ \t\r\n]*")
PLAIN = re.compile(r'[^"\\\x00-\x1f]*')
ESCAPE = re.compile(r'\\(?:["\\/bfnrt]|u[0-9a-fA-F]{4})')
SCALAR = re.compile(r"[-+.0-9A-Za-z]*")
NUMBER = re.compile(r"-?(?:0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?")
LITERALS = {"true": "boolean", "false": "boolean", "null": "null"}

READ_ERRORS = (
    OSError, EOFError, RuntimeError, NotImplementedError, ValueError,
    zipfile.BadZipFile, zlib.error, lzma.LZMAError,
)


class Refusal(Exception):
    """The input as a whole can not be used. The message is a constant of this file."""


class Problem(Exception):
    """One file can not be read completely. The message is a constant of this file."""


# --- classes instead of values ------------------------------------------------------------------


def size_class(size):
    for limit, label in ((0, "empty"), (1 << 10, "under 1 KiB"), (1 << 16, "1-64 KiB"),
                         (1 << 20, "64 KiB-1 MiB"), (1 << 24, "1-16 MiB"), (1 << 28, "16-256 MiB")):
        if size <= limit:
            return label
    return "over 256 MiB"


def length_class(length):
    for limit, label in ((0, "0"), (16, "1-16"), (64, "17-64"), (256, "65-256"), (4096, "257-4096"),
                         (65536, "4097-65536")):
        if length <= limit:
            return label
    return "over 65536"


def number_format(text, integer):
    value = float(text)
    if 946684800 <= value < 4102444800:  # the years 2000 to 2099
        return "unix seconds" if integer else "unix seconds with fraction"
    if 946684800000 <= value < 4102444800000:
        return "unix milliseconds"
    return "integer" if integer else "decimal"


def string_format(value):
    if not value:
        return "empty"
    if len(value) > 2048:
        return "text"
    if UUID.fullmatch(value):
        return "uuid"
    match = ISO_TIME.fullmatch(value)
    if match:
        fraction, zone = match.groups()
        label = "ISO 8601 date-time" + (", no zone" if not zone else ", Z" if zone == "Z" else ", offset")
        return label + (f", {len(fraction)} fraction digits" if fraction else "")
    if ISO_DATE.fullmatch(value):
        return "ISO 8601 date"
    if DIGITS.fullmatch(value):
        label = number_format(value, True)
        return "digits" if label == "integer" else label + " as string"
    if HEX.fullmatch(value):
        return "hexadecimal id"
    match = URI.fullmatch(value)
    if match and match.group(1) in URI_SCHEMES:
        return "URI " + match.group(1)
    if match and "://" in value:
        return "URI of another scheme"
    if PREFIXED_ID.fullmatch(value):
        return "prefixed id"
    if EMAIL.fullmatch(value):
        return "email address"
    return "text"


def key_label(key, allowed):
    """The key itself when this file or the owner knows it, else a placeholder."""
    if key is None or len(key) > 128:
        return "<text>"
    return short_key_label(key, allowed)


@functools.lru_cache(maxsize=4096)
def short_key_label(key, allowed):
    if key in allowed:
        return key
    if not key:
        return "<empty>"
    if KEY_SHAPE.fullmatch(key):
        words = KEY_WORD.findall(key)
        if len(words) <= 8 and all(word.lower() in KEY_WORDS for word in words):
            return key
    label = string_format(key)
    if label == "uuid":
        return "<uuid>"
    if label in ("hexadecimal id", "prefixed id"):
        return "<id>"
    if label.startswith("ISO 8601"):
        return "<date>"
    if DIGITS.fullmatch(key):
        return "<number>"
    if label.startswith("URI"):
        return "<uri>"
    return "<name withheld>" if KEY_SHAPE.fullmatch(key) else "<text>"


def stem_pattern(stem):
    if UUID.fullmatch(stem):
        return "<uuid>"
    if DIGITS.fullmatch(stem):
        return "<number>"
    if HEX.fullmatch(stem):
        return "<id>"
    match = re.fullmatch(r"(file)([-_])((?=[A-Za-z]*[0-9])[A-Za-z0-9]{12,64})(?:([-_]).*)?", stem, re.S)
    if match:
        word, separator, _, rest = match.groups()
        return f"{word}{separator}<id>" + (f"{rest}<text>" if rest else "")
    parts = re.split(r"([-_])", stem)
    if any(part in NAME_WORDS for part in parts) and all(
        part in NAME_WORDS or part in ("-", "_") or DIGITS.fullmatch(part) for part in parts
    ):
        return "".join("<number>" if DIGITS.fullmatch(part) else part for part in parts)
    return "<text>"


def name_pattern(parts):
    """The pattern of a path and its lower-case extension, or "" for an unknown extension."""
    stem, dot, extension = parts[-1].rpartition(".")
    if not dot:
        stem, extension = extension, ""
    known = extension.lower() if extension.lower() in KINDS else ""
    shown = [stem_pattern(part) for part in parts[:-1]]
    if len(shown) >= MAX_NAME_PARTS:
        shown = shown[:MAX_NAME_PARTS - 1] + ["<more folders>"]
    suffix = "." + (known or "<extension>") if dot else ""
    return "/".join(shown + [stem_pattern(stem) + suffix]), known


def file_kind(head, extension):
    for magic, kind in MAGIC:
        if head.startswith(magic):
            return kind
    if head[:4] == b"RIFF" and head[8:12] in (b"WEBP", b"WAVE"):
        return "webp" if head[8:12] == b"WEBP" else "wav"
    if head[4:8] == b"ftyp":
        return "heic" if head[8:12] in (b"heic", b"mif1") else "mp4"
    if head.startswith(b"PK\x03\x04"):
        return "office" if KINDS.get(extension) == "office" else "zip"
    kind = KINDS.get(extension, "unknown")
    if kind == "unknown" and head.lstrip()[:1] in (b"{", b"["):
        return "json"
    return kind


# --- the tree of paths --------------------------------------------------------------------------


class Node:
    """What was seen at one path. It holds counts and classes, and no value but a vocabulary."""

    __slots__ = ("shape", "depth", "listed", "free_form", "count", "present", "types", "lengths",
                 "formats", "values", "array", "keys", "children")

    def __init__(self, shape, depth, listed, free_form):
        self.shape = shape
        self.depth = depth
        self.listed = listed
        self.free_form = free_form
        self.count = 0
        self.present = 0
        self.types = collections.Counter()
        self.lengths = collections.Counter()
        self.formats = collections.Counter()
        self.values = collections.Counter()
        self.array = None
        self.keys = None
        self.children = {}

    def child(self, label):
        node = self.children.get(label)
        if node is None:
            shape = self.shape
            if (self.depth >= MAX_PATH_DEPTH or len(self.children) >= MAX_CHILDREN
                    or shape.nodes >= MAX_NODES):
                shape.not_shown += 1
                return None
            shape.nodes += 1
            shape.max_depth = max(shape.max_depth, self.depth + 1)
            # Below a key that nobody listed, the fields are unknown too. Conversations keep their
            # messages in a dictionary with identifiers as keys, so those stay readable.
            free_form = (self.free_form or label in FREE_FORM_KEYS
                         or label.startswith("<") and label not in ("<uuid>", "<id>"))
            node = Node(shape, self.depth + 1, label in VOCABULARY_KEYS, free_form)
            self.children[label] = node
        return node

    def add(self, kind):
        self.count += 1
        self.types[kind] += 1

    def add_number(self, text, integer):
        self.add("integer" if integer else "number")
        self.formats[number_format(text, integer)] += 1

    def add_string(self, value, length, level):
        self.add("string")
        self.lengths[length_class(length)] += 1
        nested = value is not None and level < MAX_JSON_IN_STRING and is_json_container(value)
        self.formats["JSON" if nested else "text" if value is None else string_format(value)] += 1
        if self.listed:
            self.values[self.vocabulary_value(value)] += 1
            if len(self.values) > MAX_VOCABULARY:
                # Clearing is not enough: later values must not start a new list.
                self.listed = False
                self.values = collections.Counter()
        if nested:
            read_documents([value], self.child("<JSON in string>"), level + 1)

    def vocabulary_value(self, value):
        if (self.free_form or value is None or not VOCABULARY_VALUE.fullmatch(value)
                or not re.search("[a-z]", value) or re.search("[0-9]{5}", value)
                or string_format(value) != "text"):
            return "other"
        return value

    def close(self, is_object, size, seen):
        if not is_object:
            low, high = self.array or (size, size)
            self.array = (min(low, size), max(high, size))
            return
        for label, count in seen.items():
            child = self.children.get(label)
            if child is not None:
                child.present += 1
                if label.startswith("<"):
                    low, high = child.keys or (count, count)
                    child.keys = (min(low, count), max(high, count))

    def records(self, path="$", parent_objects=None):
        record = {"path": path, "count": self.count, "types": dict(sorted(self.types.items()))}
        if parent_objects is not None:
            record["absent"] = parent_objects - self.present
        if self.keys:
            record["keys_per_object"] = {"min": self.keys[0], "max": self.keys[1]}
        if self.array:
            record["array_length"] = {"min": self.array[0], "max": self.array[1]}
        if self.lengths:
            record["string_length"] = dict(sorted(self.lengths.items()))
        if self.formats:
            record["formats"] = dict(sorted(self.formats.items()))
        if self.values:
            record["values"] = dict(sorted(self.values.items()))
        elif self.types["string"] and path.rpartition(".")[2] in VOCABULARY_KEYS:
            record["values"] = {"other": self.types["string"]}
        yield record
        for label, child in sorted(self.children.items()):
            if label == "[]":
                yield from child.records(path + "[]")
            elif label == "<JSON in string>":
                yield from child.records(path + "." + label)
            else:
                yield from child.records(path + "." + label, self.types["object"])


# --- a JSON reader that holds one token at a time -----------------------------------------------


class Reader:
    def __init__(self, chunks):
        self.chunks = iter(chunks)
        self.text = ""
        self.pos = 0

    def more(self):
        for chunk in self.chunks:
            if chunk:
                self.text = self.text[self.pos:] + chunk
                self.pos = 0
                return True
        return False

    def peek(self):
        """The next character that is no white space, or "" at the end."""
        while True:
            self.pos = SPACE.match(self.text, self.pos).end()
            if self.pos < len(self.text):
                return self.text[self.pos]
            if not self.more():
                return ""

    def scalar(self):
        while True:
            match = SCALAR.match(self.text, self.pos)
            if match.end() - self.pos > 1000:
                raise Problem("invalid JSON")
            if match.end() < len(self.text) or not self.more():
                self.pos = match.end()
                return match.group()

    def string(self):
        """The value, or None when it is too long to hold, and its length."""
        self.pos += 1
        parts, length, escaped = [], 0, False
        while True:
            end = PLAIN.match(self.text, self.pos).end()
            if length <= MAX_KEPT_STRING:
                parts.append(self.text[self.pos:end])
            length += end - self.pos
            self.pos = end
            if end == len(self.text):
                if not self.more():
                    raise Problem("invalid JSON")
                continue
            if self.text[end] == '"':
                self.pos += 1
                break
            while len(self.text) - self.pos < 6 and self.more():
                pass
            match = ESCAPE.match(self.text, self.pos)
            if not match:
                raise Problem("invalid JSON")
            escaped = True
            if length <= MAX_KEPT_STRING:
                parts.append(match.group())
            length += 1
            self.pos = match.end()
        if length > MAX_KEPT_STRING:
            return None, length
        value = "".join(parts)
        return (json.loads('"' + value + '"') if escaped else value), length


class Frame:
    __slots__ = ("node", "is_object", "size", "seen")

    def __init__(self, node, is_object):
        self.node = node
        self.is_object = is_object
        self.size = 0
        self.seen = {}

    def close(self):
        if self.node is not None:
            self.node.close(self.is_object, self.size, self.seen)


def next_slot(reader, frame, allowed):
    """Count the next member of the container and return the node of its value."""
    frame.size += 1
    node = frame.node
    if not frame.is_object:
        return node and node.child("[]")
    if reader.peek() != '"':
        raise Problem("invalid JSON")
    key, _ = reader.string()
    if reader.peek() != ":":
        raise Problem("invalid JSON")
    reader.pos += 1
    if node is None:
        return None
    label = key_label(key, allowed)
    child = node.child(label)
    if child is not None:
        frame.seen[label] = frame.seen.get(label, 0) + 1
    return child


def read_value(reader, node, level, allowed):
    """Read one value into `node`, or only check it when `node` is None."""
    stack = []
    while True:
        first = reader.peek()
        if first and first in "{[":
            if len(stack) >= MAX_NESTING:
                raise Problem("nested too deeply")
            reader.pos += 1
            frame = Frame(node, first == "{")
            if node is not None:
                node.add("object" if frame.is_object else "array")
            if reader.peek() == ("}" if frame.is_object else "]"):
                reader.pos += 1
                frame.close()
            else:
                stack.append(frame)
                node = next_slot(reader, frame, allowed)
                continue
        elif first == '"':
            value, length = reader.string()
            if node is not None:
                node.add_string(value, length, level)
        else:
            text = reader.scalar()
            match = NUMBER.fullmatch(text)
            if not match and text not in LITERALS:
                raise Problem("invalid JSON")
            if node is not None and match:
                node.add_number(text, match.group(1) is None and match.group(2) is None)
            elif node is not None:
                node.add(LITERALS[text])
        while stack:
            frame = stack[-1]
            after = reader.peek()
            if after == ",":
                reader.pos += 1
                node = next_slot(reader, frame, allowed)
                break
            if after != ("}" if frame.is_object else "]"):
                raise Problem("invalid JSON")
            reader.pos += 1
            frame.close()
            stack.pop()
        else:
            return


def read_documents(chunks, node, level=0):
    """Read the values that follow each other, as in JSON lines, and return their number."""
    reader = Reader(chunks)
    allowed = node.shape.allowed if node is not None else frozenset()
    documents = 0
    while reader.peek():
        read_value(reader, node, level, allowed)
        documents += 1
    return documents


def is_json_container(value):
    if value.lstrip(" \t\r\n")[:1] not in ("{", "["):
        return False
    try:
        return read_documents([value], None) == 1
    except Problem:
        return False


# --- the export ---------------------------------------------------------------------------------


class Shape:
    def __init__(self, allowed):
        self.allowed = frozenset(allowed)
        self.nodes = 0
        self.not_shown = 0
        self.max_depth = 0
        self.read_bytes = 0
        self.groups = {}
        self.incomplete = 0
        self.nested_archives = 0

    def group(self, pattern):
        if pattern not in self.groups and len(self.groups) >= MAX_GROUPS:
            pattern = "<other patterns>"
        if pattern not in self.groups:
            self.groups[pattern] = {
                "files": 0, "kinds": collections.Counter(), "sizes": collections.Counter(),
                "problems": collections.Counter(), "documents": 0, "root": None,
            }
        return self.groups[pattern]

    def problem(self, group, reason):
        group["problems"][reason] += 1
        self.incomplete += 1

    def add_file(self, parts, size, opener):
        """`opener` returns a binary stream, or is None for something that is no regular file."""
        pattern, extension = name_pattern(parts)
        group = self.group(pattern)
        group["files"] += 1
        if opener is None:
            group["kinds"]["not a file"] += 1
            self.problem(group, "link, not followed")
            return
        group["sizes"][size_class(size)] += 1
        kind = None
        try:
            with opener() as stream:
                head = stream.read(4096)
                kind = file_kind(head, extension)
                group["kinds"][kind] += 1
                self.nested_archives += kind == "zip"
                if kind == "json":
                    self.add_json(group, head, stream)
        except Problem as problem:
            self.problem(group, str(problem))
        except UnicodeDecodeError:
            self.problem(group, "not UTF-8")
        except READ_ERRORS:
            if kind is None:
                group["kinds"]["unknown"] += 1
            self.problem(group, "can not be read")

    def add_json(self, group, head, stream):
        if group["root"] is None:
            group["root"] = Node(self, 1, False, False)
            self.max_depth = max(self.max_depth, 1)
        documents = read_documents(self.decoded(head, stream), group["root"])
        if not documents:
            raise Problem("invalid JSON")
        group["documents"] += documents

    def decoded(self, head, stream):
        decoder = codecs.getincrementaldecoder("utf-8-sig")()
        block = head
        while block:
            self.read_bytes += len(block)
            if self.read_bytes > MAX_READ_BYTES:
                raise Problem("over the read limit")
            yield decoder.decode(block)
            block = stream.read(READ_BLOCK)
        yield decoder.decode(b"", True)

    def report(self):
        files, budget = [], MAX_OUTPUT_PATH_BYTES
        for pattern, group in sorted(self.groups.items()):
            entry = {"pattern": pattern, "files": group["files"]}
            for name in ("kinds", "sizes", "problems"):
                if group[name]:
                    entry[name] = dict(sorted(group[name].items()))
            if group["root"] is not None:
                paths = []
                for record in group["root"].records():
                    budget -= len(json.dumps(record)) + 16
                    if budget >= 0:
                        paths.append(record)
                    else:
                        self.not_shown += 1
                entry["json"] = {"documents": group["documents"], "paths": paths}
            files.append(entry)
        return {
            "format": "ratatoskr.export-shape",
            "allowed_keys": sorted(self.allowed),
            "max_depth": self.max_depth,
            "paths_not_shown": self.not_shown,
            "files": files,
        }


def read_zip(path, shape):
    try:
        archive = zipfile.ZipFile(path)
    except READ_ERRORS:
        raise Refusal("The input is not a readable ZIP. Download the export again, or give the "
                      "folder that you extracted.") from None
    with archive:
        entries = archive.infolist()
        if len(entries) > MAX_FILES:
            raise Refusal(f"The ZIP has more than {MAX_FILES} entries.")
        # Check every entry before the first one is read.
        for entry in entries:
            # `filename` is already cleaned by zipfile, so the check needs the original.
            name = entry.orig_filename
            parts = (name[:-1] if name.endswith("/") else name).split("/")
            if ("\\" in name or "\0" in name or re.match("[A-Za-z]:", name)
                    or any(part in ("", ".", "..") for part in parts)):
                raise Refusal("The ZIP has an entry with an unsafe path. An official export has "
                              "none, so nothing was read.")
            mode = stat.S_IFMT(entry.external_attr >> 16)
            if mode not in (0, stat.S_IFREG, stat.S_IFDIR):
                raise Refusal("The ZIP has a link or a special file. An official export has none, "
                              "so nothing was read.")
        for entry in entries:
            if not entry.is_dir():
                shape.add_file(entry.orig_filename.split("/"), entry.file_size,
                               functools.partial(archive.open, entry))


def read_folder(root, shape):
    def unreadable(_error):
        shape.problem(shape.group("<folder>"), "can not be read")

    seen = 0
    for folder, folders, names in os.walk(root, onerror=unreadable):
        folders.sort()
        relative = os.path.relpath(folder, root)
        above = [] if relative == os.curdir else relative.split(os.sep)
        links = [name for name in folders if os.path.islink(os.path.join(folder, name))]
        for name in sorted(names) + links:
            seen += 1
            if seen > MAX_FILES:
                raise Refusal(f"The folder has more than {MAX_FILES} files.")
            path = os.path.join(folder, name)
            try:
                status = os.lstat(path)
            except OSError:
                shape.problem(shape.group("<folder>"), "can not be read")
                continue
            regular = stat.S_ISREG(status.st_mode)
            shape.add_file(above + [name], status.st_size,
                           functools.partial(open, path, "rb") if regular else None)


def allowed_key(value):
    if not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_-]{0,63}", value):
        raise argparse.ArgumentTypeError("a key has 1 to 64 letters, digits, _ or -")
    return value


def run(arguments):
    if os.path.lexists(arguments.output):
        raise Refusal("The output file already exists. Delete it or choose another name.")
    if not os.path.exists(arguments.export):
        raise Refusal("The input does not exist.")
    shape = Shape(arguments.allow_key)
    print("Reading the export. A large one can take minutes.", file=sys.stderr)
    if os.path.isdir(arguments.export):
        read_folder(arguments.export, shape)
    else:
        read_zip(arguments.export, shape)
    if not shape.groups:
        raise Refusal("The input has no files.")
    text = json.dumps(shape.report(), indent=1) + "\n"
    try:
        descriptor = os.open(arguments.output, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with open(descriptor, "w", encoding="ascii", newline="\n") as output:
            output.write(text)
    except OSError:
        raise Refusal("The output file can not be written.") from None

    print(f"Files: {sum(group['files'] for group in shape.groups.values())}, "
          f"name patterns: {len(shape.groups)}, described paths: {shape.nodes}.")
    if shape.incomplete:
        print(f"{shape.incomplete} file(s) or folder(s) could not be read completely. "
              'See "problems" in the output.')
    if shape.nested_archives:
        print(f"{shape.nested_archives} ZIP file(s) inside the export were not opened. "
              "Run the script on each one.")
    if shape.not_shown:
        print('Some paths did not fit the limits. See "paths_not_shown" in the output.')
    print("The output is meant to hold structure only, but no script can prove that for your data.")
    print(f"Read {arguments.output} from start to end before you share it. README.md says what to look for.")


def main():
    if sys.version_info < (3, 9):
        sys.exit("This script needs Python 3.9 or later.")
    parser = argparse.ArgumentParser(
        description="Write the structure of a ChatGPT or Claude export, without its content.")
    parser.add_argument("export", help="the ZIP, or the folder that you extracted from it")
    parser.add_argument("--output", required=True, help="the JSON file to write; it must not exist")
    parser.add_argument("--allow-key", action="append", default=[], type=allowed_key, metavar="NAME",
                        help="print this key instead of a placeholder; repeat it for more keys")
    arguments = parser.parse_args()
    try:
        run(arguments)
    except Refusal as refusal:
        print(f"Stopped: {refusal} No output was written.", file=sys.stderr)
        return 2
    except KeyboardInterrupt:
        print("Stopped. No output was written.", file=sys.stderr)
        return 130
    except Exception as error:  # a traceback or a message could quote the export
        trace = error.__traceback__
        while trace.tb_next:
            trace = trace.tb_next
        print(f"Stopped by a defect of this script: {type(error).__name__} at line {trace.tb_lineno}. "
              "Report this line; it holds nothing of your export.", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
