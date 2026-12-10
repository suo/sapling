# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

"""
A reader for the Thrift IDL of Mononoke's config structs, enough to check a
config written as Thrift SimpleJSON against it and to write one the way the
generated Rust types serialize it.

SimpleJSON, as the servers read and write it: a struct is an object keyed by
field name; a field that is not `optional` is always written, an unset
optional field is left out; a union is an object with the one field that is
set; an enum is its number; a map is an object, with number and enum keys
written as strings; a set is an array.
"""

from __future__ import annotations

import re
from dataclasses import dataclass
from dataclasses import field
from pathlib import Path
from typing import Any
from typing import Optional

INTEGERS = {
    "byte": 8,
    "i8": 8,
    "i16": 16,
    "i32": 32,
    "i64": 64,
}
BASE_TYPES = {*INTEGERS, "bool", "string", "binary", "double", "float"}


@dataclass(frozen=True)
class Type:
    """`name` is a base type, `list`, `set`, `map`, or a declared type."""

    name: str
    args: tuple["Type", ...] = ()

    def __str__(self) -> str:
        if self.args:
            return f"{self.name}<{', '.join(map(str, self.args))}>"
        return self.name


@dataclass
class Field:
    name: str
    type: Type
    optional: bool


@dataclass
class Struct:
    name: str
    is_union: bool
    fields: dict[str, Field] = field(default_factory=dict)


@dataclass
class Schema:
    structs: dict[str, Struct] = field(default_factory=dict)
    enums: dict[str, dict[str, int]] = field(default_factory=dict)
    typedefs: dict[str, Type] = field(default_factory=dict)

    def resolve(self, type: Type) -> Type:
        while type.name in self.typedefs:
            type = self.typedefs[type.name]
        return type

    def enum_value(self, enum: str, name: str) -> int:
        return self.enums[enum][name]


TOKEN_RE = re.compile(
    r"""
    (?P<space>\s+|//[^\n]*|\#[^\n]*|/\*.*?\*/)
  | (?P<string>"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*')
  | (?P<word>[A-Za-z_][A-Za-z0-9_.]*)
  | (?P<number>-?\d+)
  | (?P<punct>[{}()<>\[\],;:=@])
    """,
    re.S | re.X,
)


def tokens(text: str) -> list[str]:
    out = []
    pos = 0
    while pos < len(text):
        match = TOKEN_RE.match(text, pos)
        if match is None:
            line = text.count("\n", 0, pos) + 1
            raise ValueError(f"line {line}: unexpected {text[pos:pos + 20]!r}")
        pos = match.end()
        if match.lastgroup != "space":
            out.append(match.group())
    return out


class Parser:
    def __init__(self, text: str):
        self.toks = tokens(text)
        self.pos = 0
        self.schema = Schema()

    def peek(self) -> Optional[str]:
        return self.toks[self.pos] if self.pos < len(self.toks) else None

    def next(self) -> str:
        tok = self.toks[self.pos]
        self.pos += 1
        return tok

    def expect(self, want: str) -> None:
        got = self.next()
        if got != want:
            raise ValueError(f"expected {want!r}, got {got!r} (token {self.pos})")

    def skip_balanced(self, open: str, close: str) -> None:
        depth = 0
        while True:
            tok = self.next()
            if tok == open:
                depth += 1
            elif tok == close:
                depth -= 1
                if depth == 0:
                    return

    def skip_annotations(self) -> None:
        # `@rust.Exhaustive`, `@thrift.Experimental{...}`, and the older
        # trailing `(rust.name = "x")` form.
        while self.peek() == "@":
            self.next()
            self.next()
            if self.peek() == "{":
                self.skip_balanced("{", "}")
        if self.peek() == "(":
            self.skip_balanced("(", ")")

    def parse_type(self) -> Type:
        name = self.next()
        args: list[Type] = []
        if self.peek() == "<":
            self.next()
            while True:
                args.append(self.parse_type())
                if self.next() == ">":
                    break
        return Type(name, tuple(args))

    def parse(self) -> Schema:
        while self.peek() is not None:
            self.skip_annotations()
            tok = self.next()
            if tok in ("include", "cpp_include", "package"):
                self.next()
            elif tok == "namespace":
                self.next()
                self.next()
            elif tok in ("struct", "union", "exception"):
                self.parse_struct(tok == "union")
            elif tok == "enum":
                self.parse_enum()
            elif tok == "typedef":
                type = self.parse_type()
                self.schema.typedefs[self.next()] = type
                self.skip_annotations()
            elif tok == "const":
                while self.peek() not in (";", None):
                    self.next()
            elif tok == "service":
                self.next()
                self.skip_balanced("{", "}")
            elif tok not in (";", ","):
                raise ValueError(f"unexpected {tok!r} at top level")
        return self.schema

    def parse_struct(self, is_union: bool) -> None:
        struct = Struct(self.next(), is_union)
        self.expect("{")
        while True:
            self.skip_annotations()
            if self.peek() == "}":
                self.next()
                break
            self.next()  # field id
            self.expect(":")
            optional = False
            if self.peek() in ("optional", "required"):
                optional = self.next() == "optional"
            type = self.parse_type()
            name = self.next()
            if self.peek() == "=":
                # A default value: ignored, as the servers ignore them.
                while self.peek() not in (";", ",", "}"):
                    if self.peek() in ("{", "["):
                        close = "}" if self.peek() == "{" else "]"
                        self.skip_balanced(self.peek(), close)
                    else:
                        self.next()
            self.skip_annotations()
            if self.peek() in (";", ","):
                self.next()
            # A field of a union is set or not; none is "always written".
            struct.fields[name] = Field(name, type, optional or is_union)
        self.skip_annotations()
        self.schema.structs[struct.name] = struct

    def parse_enum(self) -> None:
        name = self.next()
        values: dict[str, int] = {}
        self.expect("{")
        while True:
            self.skip_annotations()
            if self.peek() == "}":
                self.next()
                break
            value_name = self.next()
            self.expect("=")
            values[value_name] = int(self.next())
            self.skip_annotations()
            if self.peek() in (";", ","):
                self.next()
        self.schema.enums[name] = values


def load(path: Path) -> Schema:
    return Parser(path.read_text()).parse()


def parse_type(text: str) -> Type:
    parser = Parser(text)
    return parser.parse_type()


def apply_pending(schema: Schema, pending: dict) -> list[str]:
    """Lay expected additions over `schema`. Returns the names it added, as
    `Struct` or `Struct.field`; what the schema already has is left alone."""
    added = []
    for name, fields in pending.get("structs", {}).items():
        if name in schema.structs:
            continue
        struct = Struct(name, is_union=False)
        for field_name, type_text in fields.items():
            optional = type_text.startswith("optional ")
            if optional:
                type_text = type_text[len("optional "):]
            struct.fields[field_name] = Field(field_name, parse_type(type_text), optional)
        schema.structs[name] = struct
        added.append(name)
    for name, fields in pending.get("fields", {}).items():
        struct = schema.structs[name]
        for field_name, type_text in fields.items():
            if field_name in struct.fields:
                continue
            optional = True
            if type_text.startswith("required "):
                optional, type_text = struct.is_union, type_text[len("required "):]
            struct.fields[field_name] = Field(field_name, parse_type(type_text), optional)
            added.append(f"{name}.{field_name}")
    return added


def default(schema: Schema, type: Type) -> Any:
    """The value an unset field of `type` that is not optional is written with."""
    type = schema.resolve(type)
    if type.name in INTEGERS or type.name in ("double", "float"):
        return 0
    if type.name == "bool":
        return False
    if type.name in ("string", "binary"):
        return ""
    if type.name in ("list", "set"):
        return []
    if type.name == "map":
        return {}
    if type.name in schema.enums:
        return 0
    return complete(schema, type, {})


def complete(schema: Schema, type: Type, value: Any) -> Any:
    """`value` with every field that is always written filled in."""
    type = schema.resolve(type)
    if type.name in ("list", "set") and isinstance(value, list):
        return [complete(schema, type.args[0], item) for item in value]
    if type.name == "map" and isinstance(value, dict):
        return {key: complete(schema, type.args[1], item) for key, item in value.items()}
    struct = schema.structs.get(type.name)
    if struct is None or not isinstance(value, dict):
        return value
    out = {}
    for name, fld in struct.fields.items():
        if name in value:
            out[name] = complete(schema, fld.type, value[name])
        elif not fld.optional:
            out[name] = default(schema, fld.type)
    # Keep what the schema does not know: validate() reports it.
    for name in value:
        if name not in struct.fields:
            out[name] = value[name]
    return out


def validate(schema: Schema, type: Type, value: Any, path: str = "") -> list[str]:
    """Why `value` is not SimpleJSON for `type`. Empty when it is."""
    type = schema.resolve(type)
    where = path or "(top level)"

    def wrong(expected: str) -> list[str]:
        return [f"{where}: expected {expected}, got {value!r}"]

    if type.name in INTEGERS:
        bits = INTEGERS[type.name]
        if isinstance(value, bool) or not isinstance(value, int):
            return wrong(f"an integer ({type.name})")
        if not -(2 ** (bits - 1)) <= value < 2 ** (bits - 1):
            return [f"{where}: {value} does not fit {type.name}"]
        return []
    if type.name in ("double", "float"):
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            return wrong("a number")
        return []
    if type.name == "bool":
        return [] if isinstance(value, bool) else wrong("true or false")
    if type.name in ("string", "binary"):
        return [] if isinstance(value, str) else wrong("a string")
    if type.name in ("list", "set"):
        if not isinstance(value, list):
            return wrong("an array")
        return [
            problem
            for i, item in enumerate(value)
            for problem in validate(schema, type.args[0], item, f"{path}[{i}]")
        ]
    if type.name == "map":
        if not isinstance(value, dict):
            return wrong("an object")
        problems = []
        key_type = schema.resolve(type.args[0])
        for key, item in value.items():
            if key_type.name in INTEGERS or key_type.name in schema.enums:
                if not re.fullmatch(r"-?\d+", key):
                    problems.append(f"{where}: key {key!r} must be a number ({key_type})")
                elif key_type.name in schema.enums and int(key) not in schema.enums[
                    key_type.name
                ].values():
                    problems.append(f"{where}: key {key} is not a value of {key_type}")
            problems += validate(schema, type.args[1], item, f"{path}.{key}" if path else key)
        return problems
    if type.name in schema.enums:
        if isinstance(value, bool) or not isinstance(value, int):
            names = ", ".join(f"{n}={v}" for n, v in schema.enums[type.name].items())
            return wrong(f"a number of {type.name} ({names})")
        if value not in schema.enums[type.name].values():
            return [f"{where}: {value} is not a value of {type.name}"]
        return []
    struct = schema.structs.get(type.name)
    if struct is None:
        return [f"{where}: unknown type {type.name}"]
    if not isinstance(value, dict):
        return wrong(f"an object ({type.name})")
    problems = []
    for name, item in value.items():
        fld = struct.fields.get(name)
        if fld is None:
            kind = "variant" if struct.is_union else "field"
            known = ", ".join(struct.fields)
            problems.append(f"{where}: {type.name} has no {kind} {name!r} (it has: {known})")
            continue
        problems += validate(schema, fld.type, item, f"{path}.{name}" if path else name)
    if struct.is_union and len(value) != 1:
        problems.append(
            f"{where}: union {type.name} needs exactly one of: {', '.join(struct.fields)}"
        )
    return problems
