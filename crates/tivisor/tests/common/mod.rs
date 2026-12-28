//! Helpers for several test files.

/// Defines a function that returns assembled code. It begins in 64-bit mode.
///
/// The symbols are global, because with optimization the function can be in another object file
/// than the code.
macro_rules! machine_code {
    // The lines can use the values at the end as `{name}`.
    ($name:ident, $($line:literal),+ $(,)? $(; $($value_name:ident = $value:expr),+ $(,)?)?) => {
        std::arch::global_asm!(
            ".pushsection .rodata",
            concat!(".globl tivisor_test_", stringify!($name), "_start"),
            concat!(".hidden tivisor_test_", stringify!($name), "_start"),
            concat!("tivisor_test_", stringify!($name), "_start:"),
            $($line,)+
            ".code64",
            concat!(".globl tivisor_test_", stringify!($name), "_end"),
            concat!(".hidden tivisor_test_", stringify!($name), "_end"),
            concat!("tivisor_test_", stringify!($name), "_end:"),
            ".popsection",
            $($($value_name = const $value,)+)?
        );
        fn $name() -> &'static [u8] {
            unsafe extern "C" {
                #[link_name = concat!("tivisor_test_", stringify!($name), "_start")]
                static START: u8;
                #[link_name = concat!("tivisor_test_", stringify!($name), "_end")]
                static END: u8;
            }
            let (start, end) = (&raw const START, &raw const END);
            // SAFETY: both symbols are in the read-only block above, start first.
            unsafe { std::slice::from_raw_parts(start, end.offset_from(start) as usize) }
        }
    };
}
