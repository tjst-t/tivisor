//! Each rule for reading, with correct and wrong messages.

use std::time::Duration;

use crate::json::{
    InvalidParameter, Limits, MESSAGE_SIZE, Malformed, Members, Object, Value, read_message,
};
use crate::{USED, measure_memory};

const MAX: i64 = 9_007_199_254_740_991;

fn read(message: impl AsRef<[u8]>) -> Result<Object, Malformed> {
    read_message(message.as_ref(), Limits::REQUEST)
}

/// Reads `{"a":…}` and returns the value.
fn value(text: &str) -> Result<Value, Malformed> {
    let object = read(format!("{{\"a\":{text}}}"))?;
    let [(name, _)] = object.members() else {
        panic!("{object:?}");
    };
    assert_eq!(name, "a");
    // There is no way to take any value out of an object, only to compare it.
    Ok(copy(&object.members()[0].1))
}

fn copy(value: &Value) -> Value {
    match value {
        Value::Null => Value::Null,
        Value::Boolean(value) => Value::Boolean(*value),
        Value::Integer(value) => Value::Integer(*value),
        Value::String(value) => Value::String(value.clone()),
        Value::Array(values) => Value::Array(values.iter().map(copy).collect()),
        Value::Object(_) => panic!("not needed"),
    }
}

#[track_caller]
fn assert_string(text: &str, expected: &str) {
    assert_eq!(value(text), Ok(Value::String(expected.to_owned())));
}

#[track_caller]
fn assert_all_fail(error: Malformed, values: &[&str]) {
    for text in values {
        assert_eq!(value(text), Err(error), "{text}");
    }
}

#[test]
fn a_message_is_one_object() {
    assert_eq!(read("{}"), Ok(Object::default()));
    assert_eq!(read(" \t\r\n{ \t\r\n} \t\r\n"), Ok(Object::default()));
    let spaces = read(" { \"a\" : [ 1 , true ] , \"b\" : { } } ");
    assert_eq!(spaces, read("{\"a\":[1,true],\"b\":{}}"));
    assert!(spaces.is_ok());

    for message in ["", " ", "1", "null", "\"a\"", "[]", "[{}]", "}", "\u{a0}{}"] {
        assert_eq!(read(message), Err(Malformed::NotAnObject), "{message}");
    }
    for message in [
        "{",
        "{}{}",
        "{} {}",
        "{}1",
        "{},",
        "{}\0",
        "{}\u{a0}",
        "{\u{b}}",
        "{\u{c}}",
        "{,}",
        "{\"a\"}",
        "{\"a\":}",
        "{\"a\":1",
        "{\"a\":1,}",
        "{\"a\":1 \"b\":2}",
        "{\"a\" 1}",
        "{\"a\",1}",
        "{a:1}",
        "{'a':1}",
        "{1:1}",
        "{null:1}",
        "{\"a\":1]",
        "{\"a\":1}}",
        "{/**/}",
        "{\"",
        "{\"a",
        "{\"a\\",
        "{\"a\":\"",
    ] {
        assert_eq!(read(message), Err(Malformed::Syntax), "{message}");
    }
}

#[test]
fn other_values() {
    assert_eq!(value("null"), Ok(Value::Null));
    assert_eq!(value("true"), Ok(Value::Boolean(true)));
    assert_eq!(value("false"), Ok(Value::Boolean(false)));
    assert_eq!(value("[]"), Ok(Value::Array(vec![])));
    let array = vec![Value::Integer(1), Value::Null, Value::Array(vec![])];
    assert_eq!(value("[1,null,[]]"), Ok(Value::Array(array)));
    assert_all_fail(
        Malformed::Syntax,
        &[
            "nul",
            "nulll",
            "NULL",
            "True",
            "undefined",
            "NaN",
            "Infinity",
            "-Infinity",
            "[",
            "]",
            "[1",
            "[1,]",
            "[,1]",
            "[1 2]",
            "[1}",
            "[1,,2]",
            "[1:2]",
        ],
    );
}

#[test]
fn only_utf8() {
    assert_string("\"é€😀\u{ffff}\"", "é€😀\u{ffff}");
    for bytes in [
        // Not UTF-8 at all, too long for its character, a surrogate, and above U+10FFFF.
        b"\xff".as_slice(),
        b"\x80",
        b"\xe2\x82",
        b"\xc0\xaf",
        b"\xed\xa0\x80",
        b"\xf4\x90\x80\x80",
    ] {
        let message = [b"{\"a\":\"", bytes, b"\"}"].concat();
        assert_eq!(read(message), Err(Malformed::NotUtf8), "{bytes:x?}");
    }
    let utf16: Vec<u8> = "{}".encode_utf16().flat_map(u16::to_le_bytes).collect();
    assert_eq!(read(utf16), Err(Malformed::Syntax));
    // A byte order mark.
    assert_eq!(read("\u{feff}{}"), Err(Malformed::NotAnObject));
}

#[test]
fn only_integers_that_are_exact_in_floating_point() {
    for number in [0, 1, -1, 10, -90, 1_234_567_890, MAX - 1, MAX, -MAX] {
        assert_eq!(value(&number.to_string()), Ok(Value::Integer(number)));
    }
    assert_eq!(value("-0"), Ok(Value::Integer(0)));

    assert_all_fail(
        Malformed::IntegerOutOfRange,
        &[
            "9007199254740992",
            "-9007199254740992",
            "9223372036854775807",
            "9223372036854775808",
            "18446744073709551616",
            "18446744073709551617",
            &"9".repeat(60_000),
        ],
    );
    assert_all_fail(
        Malformed::NotAnInteger,
        &["1.0", "0.5", "-0.0", "1e2", "1E2", "1e+2", "0e0", "1.5e-3"],
    );
    assert_all_fail(
        Malformed::Syntax,
        &[
            "-", "+1", "01", "-01", "00", "- 1", "--1", ".5", "0x10", "1_000", "1a", "1 2", "١",
        ],
    );
}

#[test]
fn escapes() {
    assert_string(r#""\"\\\/\b\f\n\r\t""#, "\"\\/\u{8}\u{c}\n\r\t");
    assert_string(r#""a\u0041\u00e9\u00E9\u20ac!""#, "aAéé€!");
    assert_string(
        r#""\u0001\uffff\ud7ff\ue000""#,
        "\u{1}\u{ffff}\u{d7ff}\u{e000}",
    );
    assert_string(
        r#""\ud83d\ude00\uDBFF\uDFFF\ud800\udc00""#,
        "😀\u{10ffff}\u{10000}",
    );
    assert_string("\"\u{7f}\"", "\u{7f}");
    assert_string(r#""\u0080\u009f""#, "\u{80}\u{9f}");

    assert_all_fail(
        Malformed::LoneSurrogate,
        &[
            r#""\ud800""#,
            r#""\udc00""#,
            r#""\ud800a""#,
            r#""\ud800\n""#,
            r#""\ud800\u0041""#,
            r#""\ud800\ud800\udc00""#,
            r#""\udc00\ud800""#,
        ],
    );
    assert_all_fail(Malformed::Nul, &[r#""\u0000""#, r#""a\u0000b""#]);
    assert_all_fail(
        Malformed::Syntax,
        &[
            r#""\x41""#,
            r#""\0""#,
            r#""\'""#,
            r#""\u""#,
            r#""\u004""#,
            r#""\u00g1""#,
            r#""\u+041""#,
            r#""\u 041""#,
            r#""\u00é""#,
            r#""\u{41}""#,
            r#""\U0041""#,
            r#""\ud800\u12""#,
            "\"\0\"",
            "\"\n\"",
            "\"\t\"",
            "\"\u{1f}\"",
            "\"\\\n\"",
            "'a'",
        ],
    );
}

#[test]
fn strings_have_a_largest_length() {
    let longest = "a".repeat(1024);
    assert_string(&format!("\"{longest}\""), &longest);
    // Escapes do not count, but the bytes of the characters do.
    assert_string(&format!("\"{}\"", "\\u0061".repeat(1024)), &longest);
    assert_string(&format!("\"{}\"", "é".repeat(512)), &"é".repeat(512));
    assert_string(&format!("\"{}\"", "\\u00e9".repeat(512)), &"é".repeat(512));

    for text in [
        format!("{longest}a"),
        format!("{longest}\\n"),
        "\\u0061".repeat(1025),
        format!("{}a", "é".repeat(512)),
        format!("{}é", "a".repeat(1023)),
        format!("{}\\u00e9", "a".repeat(1023)),
    ] {
        assert_eq!(value(&format!("\"{text}\"")), Err(Malformed::StringTooLong));
        // The same for a name.
        let message = format!("{{\"{text}\":1}}");
        assert_eq!(read(message), Err(Malformed::StringTooLong));
    }
    assert!(read(format!("{{\"{longest}\":1}}")).is_ok());

    let message = format!("{{\"a\":\"{longest}a\"}}");
    assert!(read_message(message.as_bytes(), Limits::RESPONSE).is_ok());
    // In a response, only the size of the message is a limit.
    let message = format!("{{\"a\":\"{}\"}}", "a".repeat(MESSAGE_SIZE - 9));
    assert_eq!(message.len(), MESSAGE_SIZE - 1);
    assert!(read_message(message.as_bytes(), Limits::RESPONSE).is_ok());
}

#[test]
fn objects_and_arrays_have_a_largest_depth() {
    // The message itself is the first of the 8 levels.
    let arrays = |count| format!("{}{}", "[".repeat(count), "]".repeat(count));
    let objects = |count| format!("{}1{}", "{\"a\":".repeat(count), "}".repeat(count));
    assert!(value(&arrays(7)).is_ok());
    assert_eq!(value(&arrays(8)), Err(Malformed::TooDeep));
    assert!(read(objects(8)).is_ok());
    assert_eq!(read(objects(9)), Err(Malformed::TooDeep));
    assert!(read(format!("{{\"a\":[{}]}}", vec![arrays(6); 9].join(","))).is_ok());
    assert_eq!(value(&"[".repeat(60_000)), Err(Malformed::TooDeep));
    let message = format!("{{\"a\":{}", "[".repeat(60_000));
    let response = read_message(message.as_bytes(), Limits::RESPONSE);
    assert_eq!(response, Err(Malformed::TooDeep));
}

/// `{"a0":1,"a1":1,…}`
fn members(count: usize) -> String {
    let members: Vec<_> = (0..count).map(|i| format!("\"a{i}\":1")).collect();
    format!("{{{}}}", members.join(","))
}

#[test]
fn a_message_has_a_largest_number_of_elements() {
    let ones = |count| format!("[{}]", vec!["1"; count].join(","));
    // The member with the array counts too.
    assert!(value(&ones(1023)).is_ok());
    assert_eq!(value(&ones(1024)), Err(Malformed::TooManyElements));
    assert!(read(members(1024)).is_ok());
    assert_eq!(read(members(1025)), Err(Malformed::TooManyElements));
    // All objects and arrays together: 1 + 3 * 341 = 1024.
    let mixed = |count| format!("{{\"a\":[{}]}}", vec!["{\"b\":[0]}"; count].join(","));
    assert!(read(mixed(341)).is_ok());
    assert_eq!(read(mixed(342)), Err(Malformed::TooManyElements));

    for (count, expected) in [(16_383, None), (16_384, Some(Malformed::TooManyElements))] {
        let message = format!("{{\"a\":{}}}", ones(count));
        let result = read_message(message.as_bytes(), Limits::RESPONSE);
        assert_eq!(result.err(), expected);
    }
}

#[test]
fn a_message_has_a_largest_size() {
    for limits in [Limits::REQUEST, Limits::RESPONSE] {
        assert_eq!(MESSAGE_SIZE, 65_536);
        // With the NUL byte, this is exactly the limit.
        let mut message = b"{}".to_vec();
        message.resize(MESSAGE_SIZE - 1, b' ');
        assert_eq!(read_message(&message, limits), Ok(Object::default()));
        message.push(b' ');
        assert_eq!(read_message(&message, limits), Err(Malformed::TooLarge));
    }
}

#[test]
fn names_are_unique_in_an_object() {
    for message in [
        r#"{"a":1,"a":1}"#,
        r#"{"a":1,"b":2,"a":null}"#,
        // The same after its escapes.
        r#"{"a":1,"\u0061":1}"#,
        r#"{"":1,"":1}"#,
        r#"{"x":[{"a":1,"b":{},"a":1}]}"#,
    ] {
        assert_eq!(read(message), Err(Malformed::DuplicateName), "{message}");
    }
    assert!(read(r#"{"a":{"a":1},"b":{"a":1},"A":1,"":1,"a ":1}"#).is_ok());
    let many = members(1000).replace("a999\"", "a0\"");
    assert_eq!(read(many), Err(Malformed::DuplicateName));
}

/// How long this thread has run. Unlike the time of a clock, it does not include the time in which
/// a busy host runs something else.
fn processor_time() -> Duration {
    // SAFETY: zero is valid for all fields, and the kernel writes only to this variable.
    let time = unsafe {
        let mut time: libc::timespec = std::mem::zeroed();
        assert_eq!(
            libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time),
            0
        );
        time
    };
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// With fewer, a few wrong ones could be the median.
const ENOUGH_TIMES: usize = 31;

/// The median of the times that show something. A VM can measure no time at all, although the thread
/// has worked. One such time, or one that is too short, must not decide the result, so this is not
/// the shortest time.
#[track_caller]
fn usual_time(mut times: Vec<Duration>) -> Duration {
    let count = times.len();
    times.retain(|time| !time.is_zero());
    assert!(
        times.len() >= ENOUGH_TIMES,
        "CANNOT COMPARE: only {} of {count} times are not 0",
        times.len()
    );
    times.sort_unstable();
    times[times.len() / 2]
}

/// Whether the first times, for 4 times as much work as the second ones, are not much more than 4
/// times as long. With quadratic time, they would be 16 times.
#[track_caller]
fn is_linear(times: [Vec<Duration>; 2]) -> bool {
    let [all, quarter] = times;
    // Not with `map`, which would hide the caller in the message.
    let (all, quarter) = (usual_time(all), usual_time(quarter));
    println!("{all:?}, and {quarter:?} for a quarter");
    all < quarter * 9
}

/// Fails if the first message, which has 4 times as much in it as the second one, needs quadratic
/// time.
#[track_caller]
fn assert_linear_time(messages: [String; 2]) {
    let time = |message: &String| {
        let start = processor_time();
        assert!(read_message(message.as_bytes(), Limits::RESPONSE).is_ok());
        processor_time() - start
    };
    // Both are measured in turns, because the speed of the processor changes.
    let mut times = [Vec::new(), Vec::new()];
    let enough =
        |times: &Vec<Duration>| times.iter().filter(|time| !time.is_zero()).count() >= ENOUGH_TIMES;
    for _ in 0..10 * ENOUGH_TIMES {
        if times.iter().all(enough) {
            break;
        }
        for (times, message) in times.iter_mut().zip(&messages) {
            times.push(time(message));
        }
    }
    assert!(is_linear(times.clone()), "{times:?}");
}

#[test]
fn wrong_processor_times_do_not_decide() {
    let times = |usual: u64, wrong: &[u64]| {
        let mut times = vec![Duration::from_micros(usual); ENOUGH_TIMES];
        times.extend(wrong.iter().copied().map(Duration::from_micros));
        times
    };
    let wrong = [0, 0, 1, 1, 5000, 5000];
    for (all, quarter) in [(&wrong[..], &[][..]), (&[], &wrong), (&wrong, &wrong)] {
        assert!(is_linear([times(400, all), times(100, quarter)]));
        assert!(!is_linear([times(1600, all), times(100, quarter)]));
    }
    // Times of 0 say nothing, however many they are.
    let zeros = [0; 9 * ENOUGH_TIMES];
    assert!(is_linear([times(400, &zeros), times(100, &zeros)]));
    assert!(!is_linear([times(1600, &zeros), times(100, &zeros)]));
    for missing in [[1, 0], [0, 1], [1, 1], [ENOUGH_TIMES; 2]] {
        let times = missing.map(|missing| {
            let mut times = times(100, &zeros);
            times.drain(..missing);
            times
        });
        let panic = std::panic::catch_unwind(|| is_linear(times)).unwrap_err();
        let text = panic.downcast_ref::<String>().unwrap();
        assert!(text.starts_with("CANNOT COMPARE: "), "{text}");
    }
}

#[test]
fn many_names_do_not_take_quadratic_time() {
    let message = |count: usize| {
        let names: Vec<_> = (0..count).map(|i| format!("\"aaa{i:04}\":1")).collect();
        format!("{{{}}}", names.join(","))
    };
    // As many as a message can have.
    let most = MESSAGE_SIZE / "\"aaa0000\":1,".len() - 1;
    assert_linear_time([message(most), message(most / 4)]);
}

#[test]
fn many_escapes_do_not_take_quadratic_time() {
    for escape in ["\\n", "\\u00e9", "\\ud83d\\ude00", "a\\n"] {
        let message = |count: usize| format!("{{\"a\":\"{}\"}}", escape.repeat(count));
        let most = (MESSAGE_SIZE - "{\"a\":\"\"}\0".len()) / escape.len();
        assert_linear_time([message(most), message(most / 4)]);
    }
}

/// Messages of the largest size that need as much memory as possible.
fn expensive_messages() -> Vec<String> {
    let list = |start: &str, element: &dyn Fn(usize) -> String, end: &str, max: usize| {
        let mut message = start.to_owned();
        for i in 0..max {
            let element = element(i);
            if message.len() + element.len() + end.len() + 1 >= MESSAGE_SIZE {
                break;
            }
            if i > 0 {
                message.push(',');
            }
            message.push_str(&element);
        }
        message + end
    };
    let mut messages = Vec::new();
    for max in [513, 1023, 1024, 8193, 16_383] {
        let max_of = |elements: usize| max / elements;
        messages.extend([
            list("{\"a\":[", &|_| "1".into(), "]}", max),
            list("{\"a\":[", &|_| "[1]".into(), "]}", max_of(2)),
            list("{\"a\":[", &|_| "[1,1,1,1,1]".into(), "]}", max_of(6)),
            list("{\"a\":[", &|_| "{\"\":1}".into(), "]}", max_of(2)),
            list("{", &|i| format!("\"{i:x}\":1"), "}", max),
            // Long names and strings, also with escapes.
            list("{", &|i| format!("\"{i:052x}\":\"\""), "}", max),
            list(
                "{",
                &|i| format!("\"{i:x}\":\"{}\"", "a".repeat(50)),
                "}",
                max,
            ),
            list(
                "{",
                &|i| format!("\"{i:x}\":\"{}\"", "\\n".repeat(513)),
                "}",
                max,
            ),
            // Objects with one member in each other, on all levels.
            list(
                "{",
                &|i| format!("\"{i:x}\":{}1{}", "{\"\":".repeat(7), "}".repeat(7)),
                "}",
                max_of(8),
            ),
            list(
                "{",
                &|i| format!("\"{i:x}\":{}1{}", "[".repeat(7), "]".repeat(7)),
                "}",
                max_of(8),
            ),
        ]);
    }
    messages
}

#[test]
fn a_request_needs_less_than_256_kib() {
    let mut most = 0;
    let mut accepted = 0;
    for message in expensive_messages() {
        let (result, memory) = measure_memory(|| read(&message));
        accepted += usize::from(result.is_ok());
        most = most.max(memory);
        let (_, memory) =
            measure_memory(|| read_message(message.as_bytes(), Limits::RESPONSE).is_ok());
        // Twice while the array grows, and 3 times while it is moved.
        assert!(memory <= 3 << 20, "{memory} bytes: {}", &message[..60]);
    }
    println!("{most} bytes at most, {accepted} messages were accepted");
    assert!(accepted >= 20, "{accepted}");
    assert!((64 << 10..=256 << 10).contains(&most), "{most} bytes");
}

#[test]
fn a_short_string_needs_little_memory_in_a_long_message() {
    for text in ["{\"a\":\"b\"", "{\"a\":\"\\n\""] {
        let message = format!("{text}{}}}", " ".repeat(MESSAGE_SIZE - 20));
        for limits in [Limits::REQUEST, Limits::RESPONSE] {
            let (object, memory) = measure_memory(|| read_message(message.as_bytes(), limits));
            assert!(object.is_ok());
            // The smallest vector of members has room for 4.
            assert!(memory <= 512, "{memory} bytes");
        }
    }
}

#[test]
fn a_tree_has_no_unused_memory() {
    let count = 300;
    let message = format!("{{\"a\":[{}]}}", vec!["{\"b\":[0]}"; count].join(","));
    let before = USED.get();
    let object = read(message.as_str()).unwrap();
    let used = USED.get() - before;
    let (member, value) = (size_of::<(String, Value)>(), size_of::<Value>());
    // The names have one byte.
    let expected = member + 1 + count * (value + member + 1 + value);
    assert_eq!(used, expected as isize);
    drop(object);
}

fn name<T>(result: Result<T, InvalidParameter>) -> String {
    match result {
        Ok(_) => "no error".to_owned(),
        Err(InvalidParameter(name)) => name,
    }
}

#[test]
fn members_have_a_type() {
    let message = r#"{"s":"x","i":7,"b":false,"l":["x","y"],"o":{"i":1},"m":[{"i":2},{"i":3}]}"#;
    let result: Result<_, InvalidParameter> = read(message).unwrap().read(|members| {
        assert_eq!(members.required::<u64>("i")?, 7);
        assert_eq!(members.optional::<String>("s")?.as_deref(), Some("x"));
        assert!(!members.required::<bool>("b")?);
        assert_eq!(members.required::<Vec<String>>("l")?, ["x", "y"]);
        let number = |members: &mut Members| members.required::<u64>("i");
        assert_eq!(members.optional_object("o", number)?, Some(1));
        assert_eq!(members.optional_objects("m", number)?, Some(vec![2, 3]));
        assert_eq!(members.optional_object("no object", number)?, None);
        assert_eq!(members.optional_objects("no objects", number)?, None);
        assert_eq!(members.optional::<u64>("no number")?, None);
        Ok(())
    });
    assert_eq!(result, Ok(()));

    // Each type with values of the other types.
    let values = [
        "true", "1", "\"x\"", "[true]", "[1]", "[\"x\"]", "[{}]", "{}",
    ];
    fn accepted<T: crate::json::FromValue>(values: &[&str]) -> Vec<String> {
        let accepts = |value: &&&str| {
            let object = read(format!("{{\"a\":{value}}}")).unwrap();
            let result = object.read(|members| members.required::<T>("a"));
            assert!(result.is_ok() || name(result) == "a");
            let object = read(format!("{{\"a\":{value}}}")).unwrap();
            object.read(|members| members.optional::<T>("a")).is_ok()
        };
        values
            .iter()
            .filter(accepts)
            .map(|v| v.to_string())
            .collect()
    }
    assert_eq!(accepted::<bool>(&values), ["true"]);
    assert_eq!(accepted::<u64>(&values), ["1"]);
    assert_eq!(accepted::<String>(&values), ["\"x\""]);
    assert_eq!(accepted::<Vec<bool>>(&values), ["[true]"]);
    assert_eq!(accepted::<Vec<u64>>(&values), ["[1]"]);
    assert_eq!(accepted::<Vec<String>>(&values), ["[\"x\"]"]);
    assert_eq!(
        accepted::<Vec<u64>>(&["[1,true]", "[1,null]", "[]"]),
        ["[]"]
    );
    assert_eq!(accepted::<u64>(&["-1", "0", "-0"]), ["0", "-0"]);
}

#[test]
fn a_member_can_be_taken_only_once() {
    type Take = fn(&mut Members) -> Result<(), InvalidParameter>;
    let takes: [Take; 5] = [
        |members| members.optional::<u64>("a").map(|_| ()),
        |members| members.required::<u64>("a").map(|_| ()),
        |members| members.object("a", nothing),
        |members| members.optional_object("a", nothing).map(|_| ()),
        |members| members.optional_objects("a", nothing).map(|_| ()),
    ];
    // The mistake is found without the member too, so any request shows it.
    for (message, first) in [
        ("{\"a\":1}", takes[0]),
        ("{\"a\":{}}", takes[2]),
        ("{\"a\":null}", takes[0]),
        ("{}", takes[0]),
        ("{}", takes[2]),
    ] {
        for second in takes {
            let both = |members: &mut Members| {
                first(members)?;
                second(members).map_err(|InvalidParameter(name)| {
                    InvalidParameter(format!("{name} the second time"))
                })
            };
            let result = read(message).unwrap().read(both);
            assert_eq!(name(result), "a the second time", "{message}");
            let result = read(message).unwrap().read_known(both);
            assert_eq!(name(result), "a the second time", "{message}");
        }
    }
    // The same name in another object is another member.
    let result: Result<_, InvalidParameter> = read("{\"a\":{\"a\":[{\"a\":1},{\"a\":2}]}}")
        .unwrap()
        .read(|members| {
            members.object("a", |members| {
                members.optional_objects("a", |members| members.required::<u64>("a"))
            })
        });
    assert_eq!(result, Ok(Some(vec![1, 2])));

    // What is remembered does not depend on the size of the request.
    let object = read(members(1024)).unwrap();
    let (result, memory) = measure_memory(|| {
        object.read_known(|members| {
            for name in ["a0", "a1", "a2", "missing"] {
                members.optional::<u64>(name)?;
            }
            Ok::<_, InvalidParameter>(())
        })
    });
    assert_eq!(result, Ok(()));
    assert!(memory <= 256, "{memory} bytes");
}

fn nothing(_: &mut Members) -> Result<(), InvalidParameter> {
    Ok(())
}

#[test]
fn objects_have_a_type() {
    for value in [
        "true", "1", "\"x\"", "[]", "[{}]", "{}", "[{},1]", "[null]", "null",
    ] {
        let message = format!("{{\"a\":{value}}}");
        let object = |take: fn(&mut Members) -> Result<(), InvalidParameter>| {
            name(read(message.as_str()).unwrap().read(take))
        };
        let expected = |is_right: bool| if is_right { "no error" } else { "a" };
        let is_object = ["{}", "null"].contains(&value);
        assert_eq!(object(|m| m.object("a", nothing)), expected(is_object));
        let optional = object(|m| m.optional_object("a", nothing).map(|_| ()));
        assert_eq!(optional, expected(is_object));
        let is_array = ["[]", "[{}]", "null"].contains(&value);
        let array = object(|m| m.optional_objects("a", nothing).map(|_| ()));
        assert_eq!(array, expected(is_array));
    }
}

/// How a server can read a request.
fn request(message: &str, oneway: &mut bool) -> Result<Option<u64>, String> {
    enum Error {
        Close,
        Invalid(InvalidParameter),
        MethodNotFound,
    }
    impl From<InvalidParameter> for Error {
        fn from(error: InvalidParameter) -> Self {
            Self::Invalid(error)
        }
    }
    let result = read(message).unwrap().read(|members| {
        // First, because an error must not be sent as the reply to a later request.
        // An error for its type is not the same as one for a parameter with this name.
        let is_oneway = members.optional("oneway").map_err(|_| Error::Close)?;
        *oneway = is_oneway.unwrap_or(false);
        let method: String = members.required("method")?;
        members.object("parameters", |parameters| match method.as_str() {
            "Pause" => Ok(parameters.optional::<u64>("timeout_ms")?),
            "GetStatus" => Ok(None),
            _ => Err(Error::MethodNotFound),
        })
    });
    result.map_err(|error| match error {
        Error::Invalid(InvalidParameter(name)) => name,
        Error::MethodNotFound => "method not found".to_owned(),
        Error::Close => "close".to_owned(),
    })
}

#[test]
fn a_whole_request() {
    let error = |name: &str| Err(name.to_owned());
    for (message, expected) in [
        (r#"{"method":"GetStatus"}"#, Ok(None)),
        (r#"{"method":"GetStatus","parameters":null}"#, Ok(None)),
        (r#"{"method":"GetStatus","parameters":{}}"#, Ok(None)),
        (
            r#"{"method":"GetStatus","parameters":{"typo":1}}"#,
            error("typo"),
        ),
        (
            r#"{"parameters":{"timeout_ms":5},"method":"Pause"}"#,
            Ok(Some(5)),
        ),
        (
            r#"{"method":"Pause","parameters":{"timeout_ms":-5}}"#,
            error("timeout_ms"),
        ),
        (r#"{"method":"Pause","parameters":5}"#, error("parameters")),
        (
            r#"{"method":"New","parameters":{"new":1}}"#,
            error("method not found"),
        ),
        (r#"{"parameters":{}}"#, error("method")),
        (r#"{"method":"GetStatus","typo":1}"#, error("typo")),
    ] {
        let mut oneway = false;
        assert_eq!(request(message, &mut oneway), expected, "{message}");
        assert!(!oneway);
        let message = message.replacen('{', r#"{"oneway":true,"#, 1);
        assert_eq!(request(&message, &mut oneway), expected, "{message}");
        assert!(oneway);
    }

    let mut oneway = false;
    let message = r#"{"method":"GetStatus","oneway":1}"#;
    assert_eq!(request(message, &mut oneway), error("close"));
    let message = r#"{"method":"GetStatus","parameters":{"oneway":1}}"#;
    assert_eq!(request(message, &mut oneway), error("oneway"));
}

#[test]
fn null_is_the_same_as_missing() {
    for message in ["{}", "{\"a\":null}"] {
        let object = read(message).unwrap();
        let result = object.read(|members| members.optional::<u64>("a"));
        assert_eq!(result, Ok(None));
        let object = read(message).unwrap();
        assert_eq!(
            name(object.read(|members| members.required::<u64>("a"))),
            "a"
        );
    }
}

#[test]
fn unknown_members_are_refused() {
    // The first one in the message, and not in the order of the names.
    let message = r#"{"z":null,"a":1,"y":2,"b":3}"#;
    let known = |members: &mut Members| members.required::<u64>("a");
    assert_eq!(name(read(message).unwrap().read(known)), "z");
    let message = r#"{"a":1,"y":2,"b":3}"#;
    assert_eq!(name(read(message).unwrap().read(known)), "y");
    assert_eq!(read(message).unwrap().read_known(known), Ok(1));
    // Also if nothing is expected.
    assert_eq!(name(read(message).unwrap().read(nothing)), "a");
    assert_eq!(read("{}").unwrap().read(nothing), Ok(()));
    // An error for a known member comes first.
    let message = r#"{"y":2,"a":"x"}"#;
    assert_eq!(name(read(message).unwrap().read(known)), "a");
    assert_eq!(name(read(message).unwrap().read_known(known)), "a");

    // In objects in others, by the same rule as the outermost one.
    for (message, unknown) in [
        (r#"{"a":1,"o":{"a":1,"x":1}}"#, "x"),
        (r#"{"a":1,"m":[{"a":1},{"a":1,"y":1}]}"#, "y"),
        (r#"{"a":1,"p":{"a":1,"z":1}}"#, "z"),
    ] {
        let all = |members: &mut Members| {
            members.optional_object("o", known)?;
            members.optional_objects("m", known)?;
            members.object("p", |members| members.optional::<u64>("a"))?;
            known(members)
        };
        assert_eq!(name(read(message).unwrap().read(all)), unknown);
        assert_eq!(read(message).unwrap().read_known(all), Ok(1));
    }
}
