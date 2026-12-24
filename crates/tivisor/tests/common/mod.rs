//! Helpers for several test files.

/// Defines a function that returns assembled code. It begins in 64-bit mode.
macro_rules! machine_code {
    ($name:ident, $($line:literal),+ $(,)?) => {
        std::arch::global_asm!(
            ".pushsection .rodata",
            concat!("tivisor_test_", stringify!($name), "_start:"),
            $($line,)+
            ".code64",
            concat!("tivisor_test_", stringify!($name), "_end:"),
            ".popsection",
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
