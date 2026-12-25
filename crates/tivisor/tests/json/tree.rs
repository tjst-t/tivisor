//! What the tests do with whole trees.

use std::fmt::Write;

use crate::json::{ObjectWriter, TooLong, Value, ValueWriter, write_message};

/// Writes what was read.
pub fn write_again(members: &[(String, Value)]) -> Result<Vec<u8>, TooLong> {
    write_message(|message| write_members(members, message))
}

fn write_members(members: &[(String, Value)], object: &mut ObjectWriter<'_>) {
    for (name, value) in members {
        write_value(value, object.member(name));
    }
}

fn write_value(value: &Value, writer: ValueWriter<'_>) {
    match value {
        Value::Null => writer.null(),
        Value::Boolean(value) => writer.boolean(*value),
        Value::Integer(value) => writer.integer(*value),
        Value::String(value) => writer.string(value),
        Value::Array(values) => writer.array(|array| {
            for value in values {
                write_value(value, array.element());
            }
        }),
        Value::Object(object) => writer.object(|writer| write_members(object.members(), writer)),
    }
}

/// The members in a format that has nothing to do with JSON, so that `scripts/compare-json.py`
/// does not depend on the writer. Strings are hexadecimal.
pub fn describe(members: &[(String, Value)]) -> String {
    let mut text = String::new();
    describe_members(members, &mut text);
    text
}

fn describe_members(members: &[(String, Value)], text: &mut String) {
    text.push('{');
    for (name, value) in members {
        describe_string(name, text);
        describe_value(value, text);
    }
    text.push('}');
}

fn describe_value(value: &Value, text: &mut String) {
    match value {
        Value::Null => text.push('n'),
        Value::Boolean(true) => text.push('t'),
        Value::Boolean(false) => text.push('f'),
        Value::Integer(value) => write!(text, "i{value};").unwrap(),
        Value::String(value) => describe_string(value, text),
        Value::Array(values) => {
            text.push('[');
            values.iter().for_each(|value| describe_value(value, text));
            text.push(']');
        }
        Value::Object(object) => describe_members(object.members(), text),
    }
}

fn describe_string(string: &str, text: &mut String) {
    write!(text, "s{};", hex(string.as_bytes())).unwrap();
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
