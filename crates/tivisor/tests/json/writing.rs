//! What is written is valid and not too long, whatever it contains.

use crate::json::{
    Limits, MESSAGE_SIZE, TooLong, UnwritableRequest, ValueWriter, read_message, write_message,
    write_request,
};
use crate::measure_memory;

/// Writes `{"a":…}` and returns the text of the value.
fn value(write: impl FnOnce(ValueWriter<'_>)) -> String {
    let message = write_message(|message| write(message.member("a"))).unwrap();
    let text = std::str::from_utf8(&message).unwrap();
    let object = read_message(&message[..message.len() - 1], Limits::RESPONSE);
    assert!(object.is_ok(), "{object:?}: {text}");
    let text = text.strip_prefix("{\"a\":").unwrap();
    text.strip_suffix("}\0").unwrap().to_owned()
}

fn shortened(text: impl AsRef<[u8]>, limit: usize) -> String {
    let value = value(|writer| writer.shortened(text, limit));
    let text = value.strip_prefix('"').and_then(|v| v.strip_suffix('"'));
    text.unwrap().to_owned()
}

#[test]
fn values() {
    let message = write_message(|message| {
        message.member("null").null();
        message.member("booleans").array(|array| {
            array.element().boolean(true);
            array.element().boolean(false);
        });
        message.member("object").object(|object| {
            object.member("a\"b").integer(1_u64);
            object.member("empty").object(|_| ());
        });
        message.member("array").array(|array| {
            array.element().array(|_| ());
            array.element().string("x");
            array
                .element()
                .object(|object| object.member("i").integer(-2));
        });
    });
    let expected = concat!(
        r#"{"null":null,"booleans":[true,false],"object":{"a\"b":1,"empty":{}},"#,
        r#""array":[[],"x",{"i":-2}]}"#,
        "\0"
    );
    assert_eq!(message.as_deref(), Ok(expected.as_bytes()));
    assert_eq!(write_message(|_| ()).as_deref(), Ok(b"{}\0".as_slice()));
}

#[test]
fn a_member_without_a_value_is_omitted() {
    let message = write_message(|message| {
        let _ = message.member("a");
        message.member("b").array(|array| {
            let _ = array.element();
            array.element().integer(1);
            let _ = array.element();
        });
        let _ = message.member("c");
    });
    assert_eq!(message.as_deref(), Ok(b"{\"b\":[1]}\0".as_slice()));
}

#[test]
fn integers_stay_in_the_range() {
    assert_eq!(value(|writer| writer.integer(0)), "0");
    assert_eq!(value(|writer| writer.integer(-5)), "-5");
    let max = (1_u64 << 53) - 1;
    assert_eq!(value(|writer| writer.integer(max)), "9007199254740991");
    assert_eq!(value(|writer| writer.integer(max + 1)), "9007199254740991");
    assert_eq!(value(|writer| writer.integer(u64::MAX)), "9007199254740991");
    assert_eq!(
        value(|writer| writer.integer(i64::MIN)),
        "-9007199254740991"
    );
}

#[test]
fn strings_are_escaped() {
    let string = |text: &str| value(|writer| writer.string(text));
    assert_eq!(string("a/é😀\u{ffff}"), "\"a/é😀\u{ffff}\"");
    assert_eq!(string("\"\\\n\r\t"), r#""\"\\\n\r\t""#);
    assert_eq!(
        string("\u{1}\u{8}\u{1f} ~\u{7f}\u{80}\u{9b}\u{9f}\u{a0}"),
        "\"\\u0001\\u0008\\u001f ~\\u007f\\u0080\\u009b\\u009f\u{a0}\""
    );
    // The reader refuses this one.
    assert_eq!(string("a\0b"), "\"a\u{fffd}b\"");
}

#[test]
fn a_request_is_not_changed() {
    let request = |write: &dyn Fn(ValueWriter<'_>)| {
        write_request(|message| write(message.member("a")))
            .map(|message| String::from_utf8(message).unwrap())
    };
    let max = (1_i64 << 53) - 1;
    for number in [0, max, -max] {
        let expected = format!("{{\"a\":{number}}}\0");
        assert_eq!(request(&|writer| writer.integer(number)), Ok(expected));
    }
    for number in [max + 1, -max - 1, i64::MAX, i64::MIN] {
        let result = request(&|writer| writer.integer(number));
        assert_eq!(result, Err(UnwritableRequest::IntegerOutOfRange));
    }
    let expected = "{\"a\":\"\\u0001é\\n\"}\0".to_owned();
    assert_eq!(request(&|writer| writer.string("\u{1}é\n")), Ok(expected));
    let nul = Err(UnwritableRequest::Nul);
    for text in ["\0", "a\0b"] {
        assert_eq!(request(&|writer| writer.string(text)), nul);
        let name = |writer: ValueWriter<'_>| writer.object(|o| o.member(text).null());
        assert_eq!(request(&name), nul);
    }
    let long = "a".repeat(MESSAGE_SIZE);
    let result = request(&|writer| writer.string(&long));
    assert_eq!(result, Err(UnwritableRequest::TooLong));

    // A wrong element is neither left out nor forgotten, and the first error stays.
    let result = request(&|writer| {
        writer.array(|array| {
            assert!(array.element_if_it_fits(0, |element| element.integer(1)));
            assert!(!array.element_if_it_fits(0, |element| element.string("\0")));
            assert!(!array.element_if_it_fits(0, |element| element.integer(1)));
            array.element().integer(u64::MAX);
            array.element().string(&long);
        });
    });
    assert_eq!(result, nul);
}

/// Other builds do not check this.
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "the member \"c\" is written twice")]
fn a_name_cannot_be_written_twice() {
    let _ = write_message(|message| {
        // The same name in another object, or without a value, is not a mistake.
        let _ = message.member("a");
        message.member("a").object(|object| {
            object.member("a").null();
            object.member("b").null();
        });
        message.member("c").null();
        message.member("d").null();
        message.member("c").integer(1);
    });
}

#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "a request is not shortened")]
fn a_request_cannot_be_shortened() {
    let _ = write_request(|message| message.member("a").shortened("abc", 100));
}

#[test]
fn text_of_the_guest_becomes_valid() {
    assert_eq!(shortened("plain", 100), "plain");
    assert_eq!(shortened("", 100), "");
    assert_eq!(shortened(b"a\xffb\0c", 100), "a\u{fffd}b\u{fffd}c");
    // Halves of characters.
    assert_eq!(shortened(b"\xe2\x82", 100), "\u{fffd}");
    assert_eq!(
        shortened(b"\xe2\x82a\xf0\x9f\x98", 100),
        "\u{fffd}a\u{fffd}"
    );
    assert_eq!(shortened("\u{1b}[31m\"\n", 100), "\\u001b[31m\\\"\\n");
}

#[test]
fn text_is_shortened_between_characters() {
    assert_eq!(shortened("abcdef", 6), "abcdef");
    assert_eq!(shortened("abcdefg", 6), "abc…");
    // The ellipsis needs 3 bytes.
    assert_eq!(shortened("abcdefg", 3), "…");
    assert_eq!(shortened("abcdefg", 2), "");
    assert_eq!(shortened("a", 0), "");
    assert_eq!(shortened("ab", 2), "ab");
    // Neither a character nor an escape is cut.
    assert_eq!(shortened("aéééé", 8), "aéé…");
    assert_eq!(shortened("aéééé", 7), "aé…");
    assert_eq!(shortened("a\u{1}\u{1}", 9), "a…");
    assert_eq!(shortened("a\u{1}\u{1}", 12), "a\\u0001…");
    assert_eq!(shortened("a\u{1}\u{1}", 13), "a\\u0001\\u0001");
    assert_eq!(shortened("a\n\n\n\n", 7), "a\\n…");
    assert_eq!(shortened(b"\xff\xff\xff", 8), "\u{fffd}…");
    assert_eq!(shortened(b"\xff\xff\xff", 9), "\u{fffd}\u{fffd}\u{fffd}");
}

#[test]
fn shortened_text_keeps_the_limit() {
    let pieces: [&[u8]; 8] = [
        b"a",
        b"\"",
        b"\n",
        b"\0",
        b"\x01",
        b"\xff",
        "é".as_bytes(),
        "😀".as_bytes(),
    ];
    for i in 0..pieces.len() {
        for j in 0..pieces.len() {
            let text = [pieces[i], pieces[j], pieces[i]].concat().repeat(4);
            let whole = shortened(&text, 1000);
            for limit in 0..80 {
                let short = shortened(&text, limit);
                assert!(short.len() <= limit, "{limit}: {short}");
                if whole.len() <= limit {
                    assert_eq!(short, whole);
                } else if limit >= 3 {
                    let start = short.strip_suffix('…').unwrap();
                    assert!(whole.starts_with(start));
                    // Not shorter than necessary. No character needs more than 6 bytes.
                    assert!(short.len() + 6 > limit, "{limit}: {short}");
                }
            }
        }
    }
}

#[test]
fn as_many_elements_as_fit() {
    // As for events: what follows the array depends on how many are in it.
    let list = |length: usize, reserve: usize| {
        let mut count = 0_u64;
        let message = write_message(|message| {
            message.member("a").array(|array| {
                let text = "x".repeat(length);
                while array.element_if_it_fits(reserve, |element| element.string(&text)) {
                    count += 1;
                }
                // Something shorter can still fit.
                array.element_if_it_fits(reserve, |element| element.integer(7));
            });
            message.member("next").integer(count);
        });
        (message, count)
    };
    let reserve = "],\"next\":9007199254740991}\0".len();
    for length in [0, 1, 100, 997, 30_000, MESSAGE_SIZE, 10 * MESSAGE_SIZE] {
        let (message, count) = list(length, reserve);
        let message = message.unwrap();
        let object = read_message(&message[..message.len() - 1], Limits::RESPONSE);
        // For the shortest strings, there are more elements than a client accepts.
        assert!(object.is_ok() || count > 16_000, "{length}: {object:?}");
        let text = std::str::from_utf8(&message).unwrap();
        assert!(text.ends_with(&format!("],\"next\":{count}}}\0")));
        // One more would not have fit.
        let used = "{\"a\":[".len() + count as usize * (length + 3);
        assert!(used + length + 2 + reserve > MESSAGE_SIZE, "{length}");
    }
    // {"a":["…"],"next":1} and the NUL byte: exactly the largest size.
    let reserve = "],\"next\":1}\0".len();
    let length = MESSAGE_SIZE - "{\"a\":[\"\"".len() - reserve;
    let (message, count) = list(length, reserve);
    assert_eq!((message.unwrap().len(), count), (MESSAGE_SIZE, 1));
    assert_eq!(list(length + 1, reserve).1, 0);

    // What does not write anything does not count as an element.
    let message = write_message(|message| {
        message.member("a").array(|array| {
            assert!(!array.element_if_it_fits(0, |_| ()));
            assert!(array.element_if_it_fits(0, |element| element.integer(1)));
            assert!(!array.element_if_it_fits(0, |_| ()));
            assert!(array.element_if_it_fits(0, |element| element.integer(2)));
        });
    });
    assert_eq!(message.as_deref(), Ok(b"{\"a\":[1,2]}\0".as_slice()));

    let long = "x".repeat(MESSAGE_SIZE);
    let message = write_message(|message| {
        message.member("a").array(|array| {
            assert!(!array.element_if_it_fits(0, |element| element.shortened(&long, usize::MAX)));
        });
    });
    assert_eq!(message.as_deref(), Ok(b"{\"a\":[]}\0".as_slice()));
    // A message that is already too long stays too long.
    let result = write_message(|message| {
        // This is left out as a whole, so there is room again.
        message.member("a").shortened(&long, usize::MAX);
        message.member("b").array(|array| {
            assert!(!array.element_if_it_fits(0, |element| element.integer(1)));
        });
    });
    assert_eq!(result, Err(TooLong));
}

#[test]
fn a_message_is_never_too_long() {
    // Everything but the string: {"a":""} and the NUL byte.
    let longest = MESSAGE_SIZE - 9;
    let message = |text: &str| write_message(|message| message.member("a").string(text));
    assert_eq!(message(&"a".repeat(longest)).unwrap().len(), MESSAGE_SIZE);
    assert_eq!(message(&"a".repeat(longest + 1)), Err(TooLong));
    assert_eq!(message(&"\u{1}".repeat(longest / 6 + 1)), Err(TooLong));

    // What comes later does not make it valid again, and needs no memory.
    let long = "a".repeat(1 << 20);
    let (result, memory) = measure_memory(|| {
        write_message(|message| {
            message.member("a").string(&long);
            message.member("b").integer(1);
            message.member("c").array(|array| {
                for _ in 0..100_000 {
                    array.element().integer(u64::MAX);
                }
            });
        })
    });
    assert_eq!(result, Err(TooLong));
    assert!(memory <= 2 * MESSAGE_SIZE, "{memory} bytes");

    let (_, memory) = measure_memory(|| shortened(&long, 1024));
    assert!(memory <= 8 << 10, "{memory} bytes");
}
