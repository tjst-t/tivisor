//! How values become bytes, and back.
//!
//! The input is not trusted. Every length and count is compared with what is left of the input
//! before memory is allocated for it. The limits come from the caller, who knows the kind of data:
//! how many items a list can have, and how much memory all lists together.
//!
//! [`record`](crate::record) and [`codes`](crate::codes) create both directions from one list. The
//! list has to name every field or variant, otherwise it does not compile.
//!
//! A type must not contain itself, not even in a list or a box. Nothing limits the depth, so data
//! could make [`Item::read`] use up the stack, which ends the process.
//!
//! Numbers are little endian. A list begins with the number of its items, as a `u32`. The format of
//! saved states is made of these values, so a change here is a change of that format.

mod layout;

pub use layout::{Layout, list};

/// What is wrong with the data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The data end before the last value.
    Truncated,
    /// The data go on after the last value.
    ExtraData,
    /// A list is too long.
    TooMany {
        /// How many items there are.
        count: u64,
        /// How many there can be.
        max: usize,
    },
    /// The lists up to here need too much memory.
    Memory,
    /// An item has a value that it can never have.
    Value(&'static str),
}

impl From<&'static str> for Error {
    fn from(item: &'static str) -> Self {
        Self::Value(item)
    }
}

/// The bytes that were not read yet.
pub struct Reader<'a> {
    data: &'a [u8],
    /// How many bytes can still be allocated.
    memory: usize,
}

impl<'a> Reader<'a> {
    /// Lists can allocate `memory` bytes. That has to be a limit for this kind of data.
    pub fn new(data: &'a [u8], memory: usize) -> Self {
        Self { data, memory }
    }

    /// How many bytes can still be allocated.
    pub fn memory(&self) -> usize {
        self.memory
    }

    /// Fails if there is something after the last value.
    pub fn finish(&self) -> Result<(), Error> {
        match self.data {
            [] => Ok(()),
            _ => Err(Error::ExtraData),
        }
    }

    /// The next bytes, for a value that is made of them.
    pub fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        let (taken, rest) = self.data.split_first_chunk().ok_or(Error::Truncated)?;
        self.data = rest;
        Ok(*taken)
    }

    /// The next bytes, for a value that keeps a copy of them.
    pub fn bytes(&mut self, len: usize) -> Result<&[u8], Error> {
        let (taken, rest) = self.data.split_at_checked(len).ok_or(Error::Truncated)?;
        self.memory = self.memory.checked_sub(len).ok_or(Error::Memory)?;
        self.data = rest;
        Ok(taken)
    }
}

/// Reads a value from data that must have nothing else. Lists can allocate `memory` bytes.
pub fn read_all<T: Item<E>, E: From<Error>>(data: &[u8], memory: usize) -> Result<T, E> {
    let mut input = Reader::new(data, memory);
    let item = T::read(&mut input)?;
    input.finish()?;
    Ok(item)
}

/// A value with a fixed place in the data.
///
/// `E` is the error of the program that reads the data. As a parameter of the trait, it also lets
/// that program implement the trait for the types of other crates.
pub trait Item<E>: Sized {
    /// The least number of bytes that any value needs. Never zero, because it limits how many
    /// items a list can have.
    const MIN_LEN: usize;

    /// Fails if [`Self::read`] would not accept the value.
    fn write(&self, out: &mut Vec<u8>) -> Result<(), E>;
    /// Does not trust the data.
    fn read(input: &mut Reader<'_>) -> Result<Self, E>;

    /// Returns the words for what [`Self::write`] writes, and adds the types in there to `layout`.
    /// Only tests of a format call this. The macros implement it. If the format of a type written
    /// by hand has such a test, it needs an implementation too.
    fn layout(layout: &mut Layout) -> String {
        let _ = layout;
        panic!("{} does not say its layout", std::any::type_name::<Self>())
    }
}

macro_rules! integers {
    ($($type:ty),+) => {$(
        impl<E: From<Error>> Item<E> for $type {
            const MIN_LEN: usize = size_of::<$type>();

            fn write(&self, out: &mut Vec<u8>) -> Result<(), E> {
                out.extend(self.to_le_bytes());
                Ok(())
            }

            fn read(input: &mut Reader<'_>) -> Result<Self, E> {
                Ok(<$type>::from_le_bytes(input.array()?))
            }

            fn layout(_: &mut Layout) -> String {
                stringify!($type).into()
            }
        }
    )+};
}
integers!(u8, u16, u32, u64, i64, i128);

impl<E: From<Error>> Item<E> for bool {
    const MIN_LEN: usize = 1;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), E> {
        u8::from(*self).write(out)
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, E> {
        match <u8 as Item<E>>::read(input)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Error::Value("a flag that is neither 0 nor 1").into()),
        }
    }

    fn layout(_: &mut Layout) -> String {
        "bool".into()
    }
}

/// A flag, and the value only if the flag is 1.
impl<E: From<Error>, T: Item<E>> Item<E> for Option<T> {
    const MIN_LEN: usize = 1;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), E> {
        Item::<E>::write(&self.is_some(), out)?;
        self.iter().try_for_each(|value| value.write(out))
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, E> {
        <bool as Item<E>>::read(input)?
            .then(|| T::read(input))
            .transpose()
    }

    fn layout(layout: &mut Layout) -> String {
        format!("optional {}", T::layout(layout))
    }
}

/// Only the value.
impl<E: From<Error>, T: Item<E>> Item<E> for Box<T> {
    const MIN_LEN: usize = T::MIN_LEN;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), E> {
        T::write(self, out)
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, E> {
        let left = input.memory.checked_sub(size_of::<T>());
        input.memory = left.ok_or(Error::Memory)?;
        T::read(input).map(Self::new)
    }

    fn layout(layout: &mut Layout) -> String {
        T::layout(layout)
    }
}

/// One value after the other.
impl<E: From<Error>, A: Item<E>, B: Item<E>> Item<E> for (A, B) {
    const MIN_LEN: usize = A::MIN_LEN + B::MIN_LEN;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), E> {
        self.0.write(out)?;
        self.1.write(out)
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, E> {
        Ok((A::read(input)?, B::read(input)?))
    }

    fn layout(layout: &mut Layout) -> String {
        format!("({}, {})", A::layout(layout), B::layout(layout))
    }
}

/// Only the values. Their number is a part of the format.
impl<E: From<Error>, T: Item<E>, const N: usize> Item<E> for [T; N] {
    const MIN_LEN: usize = N * T::MIN_LEN;

    fn write(&self, out: &mut Vec<u8>) -> Result<(), E> {
        self.iter().try_for_each(|value| value.write(out))
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, E> {
        let values = read_items::<T, E>(input, N)?;
        // The vector does not stay.
        input.memory += N * size_of::<T>();
        values.try_into().map_err(|_| Error::Truncated.into())
    }

    fn layout(layout: &mut Layout) -> String {
        format!("[{}; {N}]", T::layout(layout))
    }
}

fn read_items<T: Item<E>, E: From<Error>>(
    input: &mut Reader<'_>,
    count: usize,
) -> Result<Vec<T>, E> {
    const { assert!(T::MIN_LEN > 0) };
    if count > input.data.len() / T::MIN_LEN {
        return Err(Error::Truncated.into());
    }
    // A value can need far more memory than bytes, for example an option that is not there.
    let memory = count.checked_mul(size_of::<T>());
    let left = memory.and_then(|memory| input.memory.checked_sub(memory));
    input.memory = left.ok_or(Error::Memory)?;
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        items.push(T::read(input)?);
    }
    Ok(items)
}

/// The least number of bytes of a list, for its count.
pub const LIST_MIN_LEN: usize = 4;

/// Writes how many items there are, and then the items.
pub fn write_list<T: Item<E>, E: From<Error>>(
    items: &[T],
    max: usize,
    out: &mut Vec<u8>,
) -> Result<(), E> {
    let count = items.len() as u64;
    match u32::try_from(count) {
        Ok(count) if items.len() <= max => Item::<E>::write(&count, out)?,
        _ => return Err(Error::TooMany { count, max }.into()),
    }
    items.iter().try_for_each(|item| item.write(out))
}

/// Reads at most `max` items.
pub fn read_list<T: Item<E>, E: From<Error>>(
    input: &mut Reader<'_>,
    max: usize,
) -> Result<Vec<T>, E> {
    let count = <u32 as Item<E>>::read(input)?;
    match usize::try_from(count) {
        Ok(count) if count <= max => read_items(input, count),
        _ => Err(Error::TooMany {
            count: count.into(),
            max,
        }
        .into()),
    }
}

/// Makes a struct an [`Item`](crate::codec::Item) that consists of its fields, in the order of the
/// list.
///
/// ```text
/// record!(ErrorType; Type {
///     number: u32,
///     list: Vec<u64> [100], // at most 100 items
/// } check Type::check);
/// ```
///
/// `check` is optional. It is a function from `&Type` to `Result<(), E>`. `E` can be anything that
/// becomes the type of the errors, for example a text that names what is wrong. It runs in both
/// directions, after the checks of the fields.
///
/// If the list has all fields of a struct of the KVM API, in their order and with the padding,
/// the bytes are the same as in the memory of the kernel.
#[macro_export]
macro_rules! record {
    ($error:path; @min_len $type:ty) => { <$type as $crate::codec::Item<$error>>::MIN_LEN };
    ($error:path; @min_len $type:ty, $max:expr) => { $crate::codec::LIST_MIN_LEN };
    ($error:path; @write $out:ident, $value:ident) => {
        $crate::codec::Item::<$error>::write($value, $out)?
    };
    ($error:path; @write $out:ident, $value:ident, $max:expr) => {
        $crate::codec::write_list::<_, $error>($value, $max, $out)?
    };
    ($error:path; @read $input:ident, $type:ty) => {
        <$type as $crate::codec::Item<$error>>::read($input)?
    };
    ($error:path; @read $input:ident, $type:ty, $max:expr) => {
        $crate::codec::read_list::<_, $error>($input, $max)?
    };
    ($error:path; @layout $layout:ident, $type:ty) => {
        <$type as $crate::codec::Item<$error>>::layout($layout)
    };
    ($error:path; @layout $layout:ident, $type:ty, $max:expr) => {{
        // The type is `Vec<T>`.
        fn item<T: $crate::codec::Item<$error>>(
            _: std::marker::PhantomData<Vec<T>>,
            layout: &mut $crate::codec::Layout,
        ) -> String {
            T::layout(layout)
        }
        $crate::codec::list(&item(std::marker::PhantomData::<$type>, $layout), $max)
    }};
    ($error:path; $record:ty {
        $($field:ident: $type:ty $([$max:expr])?),+ $(,)?
    } $(check $check:expr)?) => {
        impl $crate::codec::Item<$error> for $record {
            const MIN_LEN: usize =
                0 $(+ $crate::record!($error; @min_len $type $(, $max)?))+;

            fn write(&self, out: &mut Vec<u8>) -> Result<(), $error> {
                let Self { $($field),+ } = self;
                $($crate::record!($error; @write out, $field $(, $max)?);)+
                $($check(self).map_err(<$error>::from)?;)?
                Ok(())
            }

            fn read(input: &mut $crate::codec::Reader<'_>) -> Result<Self, $error> {
                let record = Self {
                    $($field: $crate::record!($error; @read input, $type $(, $max)?)),+
                };
                $($check(&record).map_err(<$error>::from)?;)?
                Ok(record)
            }

            fn layout(layout: &mut $crate::codec::Layout) -> String {
                let fields = [$((
                    stringify!($field),
                    $crate::record!($error; @layout layout, $type $(, $max)?),
                )),+];
                layout.record(stringify!($record), &fields)
            }
        }
    };
}

/// Makes an enum an [`Item`](crate::codec::Item): a number, and then the data of the variant, if it
/// has any. The text describes the number in errors.
///
/// ```text
/// codes!(ErrorType; Type: u8 as "kind of something" {
///     First = 1,
///     Second(name: DataType) = 2,
/// });
/// ```
#[macro_export]
macro_rules! codes {
    ($error:path; $type:ty: $int:ty as $name:literal {
        $($variant:ident $(($value:ident: $item:ty))? = $code:literal),+ $(,)?
    }) => {
        impl $crate::codec::Item<$error> for $type {
            const MIN_LEN: usize = size_of::<$int>();

            fn write(&self, out: &mut Vec<u8>) -> Result<(), $error> {
                match self {
                    $(Self::$variant $(($value))? => {
                        let code: $int = $code;
                        $crate::codec::Item::<$error>::write(&code, out)?;
                        $(<$item as $crate::codec::Item<$error>>::write($value, out)?;)?
                    })+
                }
                Ok(())
            }

            #[deny(unreachable_patterns)]
            fn read(input: &mut $crate::codec::Reader<'_>) -> Result<Self, $error> {
                match <$int as $crate::codec::Item<$error>>::read(input)? {
                    $($code => Ok(Self::$variant $((
                        <$item as $crate::codec::Item<$error>>::read(input)?
                    ))?),)+
                    _ => Err($crate::codec::Error::Value($name).into()),
                }
            }

            fn layout(layout: &mut $crate::codec::Layout) -> String {
                let codes = [$((
                    $code,
                    stringify!($variant),
                    None $(.or(Some(<$item as $crate::codec::Item<$error>>::layout(layout))))?,
                )),+];
                layout.codes(stringify!($type), stringify!($int), &codes, |data| {
                    let mut input = $crate::codec::Reader::new(data, usize::MAX);
                    <Self as $crate::codec::Item<$error>>::read(&mut input).is_err()
                })
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    enum Shape {
        Point,
        Lines(Vec<u16>),
    }
    #[derive(Debug, PartialEq)]
    struct Picture {
        id: u64,
        shape: Shape,
        title: Option<Lines>,
    }
    #[derive(Debug, PartialEq)]
    struct Lines {
        list: Vec<u16>,
    }
    record!(Error; Lines { list: Vec<u16> [3] });
    codes!(Error; Shape: u8 as "a shape" { Point = 1, Lines(lines: Vec<u16>) = 2 });
    record!(Error; Picture { id: u64, shape: Shape, title: Option<Lines> } check |p: &Picture| {
        if p.id == 0 { Err("no ID") } else { Ok(()) }
    });

    /// This one has no limit for its length, but the memory has.
    impl Item<Error> for Vec<u16> {
        const MIN_LEN: usize = LIST_MIN_LEN;

        fn write(&self, out: &mut Vec<u8>) -> Result<(), Error> {
            write_list(self, usize::MAX, out)
        }

        fn read(input: &mut Reader<'_>) -> Result<Self, Error> {
            read_list(input, usize::MAX)
        }
    }

    fn read(data: &[u8], memory: usize) -> Result<Picture, Error> {
        read_all(data, memory)
    }

    /// The crate `tivisor` has more tests of these, with the format of saved states.
    #[test]
    fn a_program_can_use_the_errors_of_this_crate() {
        let shape = Shape::Lines(vec![5, 6]);
        let title = Some(Lines { list: vec![7] });
        let picture = Picture {
            id: 9,
            shape,
            title,
        };
        let mut data = Vec::new();
        picture.write(&mut data).unwrap();
        let expected = [
            &[9, 0, 0, 0, 0, 0, 0, 0][..],
            &[2, 2, 0, 0, 0, 5, 0, 6, 0],
            &[1, 1, 0, 0, 0, 7, 0],
        ];
        assert_eq!(data, expected.concat());
        assert_eq!(read(&data, 6), Ok(picture));
        // Three numbers with two bytes each.
        assert_eq!(read(&data, 5), Err(Error::Memory));
        for len in 0..data.len() {
            assert_eq!(read(&data[..len], 6), Err(Error::Truncated), "{len}");
        }
        assert_eq!(read(&[&data[..], &[0]].concat(), 6), Err(Error::ExtraData));

        let with = |position: usize, byte: u8| {
            let mut data = data.clone();
            data[position] = byte;
            read(&data, 100)
        };
        assert_eq!(with(0, 0), Err(Error::Value("no ID")));
        assert_eq!(with(8, 3), Err(Error::Value("a shape")));
        let flag = "a flag that is neither 0 nor 1";
        assert_eq!(with(17, 2), Err(Error::Value(flag)));
        let too_many = Error::TooMany { count: 4, max: 3 };
        assert_eq!(with(18, 4), Err(too_many));
        // The number is compared with the rest of the data before there is memory for it.
        assert_eq!(with(12, 255), Err(Error::Truncated));
    }

    #[test]
    fn the_layout_has_every_part() {
        #[derive(Debug, PartialEq)]
        enum Kind {
            Small,
            Large(Lines),
        }
        codes!(Error; Kind: u16 as "a kind" { Small = 1, Large(lines: Lines) = 0x102 });
        struct All {
            kinds: Vec<Kind>,
            pair: (u8, [Option<bool>; 3]),
        }
        record!(Error; All { kinds: Vec<Kind> [7], pair: (u8, [Option<bool>; 3]) });
        let mut layout = Layout::default();
        assert_eq!(All::layout(&mut layout), "All");
        let expected = [
            "Lines #1 list: up to 3 of u16",
            "Kind: one of these u16",
            "Kind = 1: Small",
            "Kind = 258: Large, then Lines",
            "All #1 kinds: up to 7 of Kind",
            "All #2 pair: (u8, [optional bool; 3])",
        ];
        assert_eq!(layout.lines().collect::<Vec<_>>(), expected);
        // Again, this adds nothing.
        All::layout(&mut layout);
        assert_eq!(layout.lines().count(), expected.len());
    }

    #[test]
    #[should_panic = "accepts the unknown number 7"]
    fn a_number_that_is_not_refused_is_found() {
        let codes = [(1, "One", None)];
        Layout::default().codes("Number", "u8", &codes, |data| data[0] != 7);
    }

    #[test]
    #[should_panic = "does not say its layout"]
    fn a_layout_cannot_be_forgotten() {
        <Vec<u16> as Item<Error>>::layout(&mut Layout::default());
    }

    #[test]
    fn what_could_not_be_read_is_not_written() {
        let write = |picture: Picture| picture.write(&mut Vec::new());
        let picture = |id, list| Picture {
            id,
            shape: Shape::Point,
            title: Some(Lines { list }),
        };
        assert_eq!(write(picture(1, vec![0; 3])), Ok(()));
        assert_eq!(write(picture(0, vec![])), Err(Error::Value("no ID")));
        let too_many = Error::TooMany { count: 4, max: 3 };
        assert_eq!(write(picture(1, vec![0; 4])), Err(too_many));
    }
}
