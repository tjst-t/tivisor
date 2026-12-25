#!/usr/bin/python3 -I
"""Compares how TiVisor and the json module of Python read the same messages.

Usage, in any directory:

    python3 -I scripts/compare-json.py [NUMBER OF MESSAGES, by default 100000]

It needs cargo. The messages are the same ones as in crates/tivisor/tests/json/broken.rs: correct
ones, and correct ones that were broken a little. For each message, and for the limits of a request
and of a response:

- If TiVisor accepts it, Python has to read the same value, also from what TiVisor writes again.
- If TiVisor refuses it, Python has to refuse it too, or it has to break the rule that TiVisor
  names. Python checks the rules here on its own.

The exit code is 0 only if that is true for all messages. A difference is shown with its seed. To
see what TiVisor does with that message:

    TIVISOR_JSON_SEED=<seed> cargo test --test json broken_messages -- --nocapture
"""

import collections
import json
import os
import pathlib
import subprocess
import sys
import tempfile

MAX_INTEGER = 2**53 - 1
LEVELS = 8
MESSAGE_SIZE = 64 * 1024
# Elements and bytes of a string, see 2.2 and 11 in 02-vmm-socket.md.
LIMITS = {"request": (1024, 1024), "response": (16384, 65536)}


class Members(list):
    """The members of an object in their order, also with names that repeat."""


class NotAnInteger:
    pass


class OutOfRange:
    pass


class NotANumber:
    pass


def read_integer(text):
    # Python refuses to convert very long ones.
    if len(text) > 100 or abs(int(text)) > MAX_INTEGER:
        return OutOfRange()
    return int(text)


def read(message):
    """Returns the value, or raises ValueError or RecursionError."""
    return json.loads(
        message.decode("utf-8"),
        object_pairs_hook=Members,
        parse_int=read_integer,
        parse_float=lambda _: NotAnInteger(),
        parse_constant=lambda _: NotANumber(),
    )


def broken_rules(message, value, limits):
    """The names of the errors in reader.rs for the rules that the message breaks."""
    max_elements, max_string = LIMITS[limits]
    rules = set()
    elements = 0

    def check_string(string):
        if "\0" in string:
            rules.add("Nul")
        if any("\ud800" <= character <= "\udfff" for character in string):
            rules.add("LoneSurrogate")
        if len(string.encode("utf-8", "surrogatepass")) > max_string:
            rules.add("StringTooLong")

    def check(value, level):
        nonlocal elements
        if isinstance(value, (Members, list)):
            elements += len(value)
            if level > LEVELS:
                rules.add("TooDeep")
        if isinstance(value, Members):
            names = [name for name, _ in value]
            if len(set(names)) < len(names):
                rules.add("DuplicateName")
            for name, member in value:
                check_string(name)
                check(member, level + 1)
        elif isinstance(value, list):
            for element in value:
                check(element, level + 1)
        elif isinstance(value, str):
            check_string(value)
        elif isinstance(value, NotAnInteger):
            rules.add("NotAnInteger")
        elif isinstance(value, OutOfRange):
            rules.add("IntegerOutOfRange")
        elif isinstance(value, NotANumber):
            rules.add("Syntax")

    if len(message) >= MESSAGE_SIZE:
        rules.add("TooLarge")
    if not isinstance(value, Members):
        rules.add("NotAnObject")
    check(value, 1)
    if elements > max_elements:
        rules.add("TooManyElements")
    return rules


def describe(value):
    """The same format as describe() in crates/tivisor/tests/json/tree.rs."""
    if value is None:
        return "n"
    if value is True:
        return "t"
    if value is False:
        return "f"
    if isinstance(value, int):
        return f"i{value};"
    if isinstance(value, str):
        return f"s{value.encode('utf-8').hex()};"
    if isinstance(value, Members):
        members = (describe(name) + describe(member) for name, member in value)
        return "{" + "".join(members) + "}"
    return "[" + "".join(map(describe, value)) + "]"


def difference(limits, message, result):
    """Returns what is wrong with the result of TiVisor, or None."""
    kind, *details = result
    try:
        value = read(message)
    except (ValueError, RecursionError) as error:
        return None if kind == "refused" else f"Python refuses it: {error}"
    rules = broken_rules(message, value, limits)
    if kind == "refused":
        return None if details[0] in rules else f"refused {details[0]}, but broken are {rules}"
    if rules:
        return f"accepted, but broken are {rules}"
    description, again = details
    if describe(value) != description:
        return f"Python reads {describe(value)}, and TiVisor {description}"
    again = bytes.fromhex(again)
    if describe(read(again)) != description:
        return f"TiVisor writes something else: {again}"
    return None


def main():
    count = int(sys.argv[1]) if len(sys.argv) > 1 else 100_000
    root = pathlib.Path(__file__).resolve().parent.parent
    results = collections.Counter()
    differences = 0
    with tempfile.TemporaryDirectory() as directory:
        path = os.path.join(directory, "messages")
        command = ["cargo", "test", "--quiet", "--release", "-p", "tivisor", "--test", "json"]
        command += ["--", "--ignored", "--exact", "broken::write_comparison"]
        variables = {"TIVISOR_JSON_COMPARISON": path, "TIVISOR_JSON_COUNT": str(count)}
        subprocess.run(command, cwd=root, env=os.environ | variables, check=True)
        with open(path, encoding="ascii") as lines:
            for line in lines:
                limits, seed, message, *result = line.split()
                message = bytes.fromhex(message[1:])
                results[limits, "accepted" if result[0] == "ok" else result[1]] += 1
                error = difference(limits, message, result)
                if error is not None:
                    differences += 1
                    if differences <= 10:
                        print(f"DIFFERENT: {limits}, seed {seed}: {message}\n    {error}")
    for (limits, result), number in sorted(results.items()):
        print(f"{limits:10}{result:20}{number:10}")
    print(f"{differences} differences in {results.total()} results")
    if differences or results.total() != 2 * count or not count:
        sys.exit(1)


main()
