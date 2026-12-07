//! Quoting of the helper's elevated command line: what `join` builds splits
//! back into the same arguments with Windows' own splitter, so an endpoint
//! ID or a path with spaces reaches the helper whole.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg_attr(windows, allow(unsafe_code))]

use lc_win_audio::args::{join, quote};

#[test]
fn plain_arguments_stay_as_they_are() {
    for plain in [
        "install",
        "--endpoint",
        "{0.0.1.00000000}.{6e0a2d4c-1b7f-4a39-9c2e-5d8b7f1a0c33}",
        "S-1-5-21-1004336348-1177238915-682003330-1001",
        r"C:\dir\file.dll",
    ] {
        assert_eq!(quote(plain), plain);
    }
}

#[test]
fn spaces_quotes_and_backslashes_before_quotes_are_escaped() {
    assert_eq!(quote(""), r#""""#);
    assert_eq!(quote("a b"), r#""a b""#);
    assert_eq!(quote("a\tb"), "\"a\tb\"");
    assert_eq!(quote(r#"say "hi""#), r#""say \"hi\"""#);
    assert_eq!(quote(r"C:\my dir\"), r#""C:\my dir\\""#);
    assert_eq!(quote(r" \"), r#"" \\""#, "a space then a final backslash");
    assert_eq!(quote(r#"a\"b"#), r#""a\\\"b""#);
    assert_eq!(quote(r"a\\b c"), r#""a\\b c""#);
    assert_eq!(
        join(&["install".to_owned(), "a b".to_owned(), String::new()]),
        r#"install "a b" """#
    );
}

#[cfg(windows)]
mod windows_splitter {
    use lc_win_audio::args::join;
    use proptest::prelude::*;
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::UI::Shell::CommandLineToArgvW;

    /// Splits a whole command line the way a Windows program receives it.
    fn split(line: &str) -> Vec<String> {
        let wide = HSTRING::from(line);
        let mut count = 0i32;
        // SAFETY: the returned array of `count` strings is freed once below.
        unsafe {
            let argv = CommandLineToArgvW(&wide, &mut count);
            assert!(!argv.is_null(), "CommandLineToArgvW failed");
            let args = (0..usize::try_from(count).unwrap())
                .map(|i| (*argv.add(i)).to_string().unwrap())
                .collect();
            let _freed = LocalFree(Some(HLOCAL(argv.cast())));
            args
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2048))]

        #[test]
        fn windows_splits_the_line_back_into_the_same_arguments(
            args in proptest::collection::vec(r#"[^\x00]{0,12}|[ "\\a\t]{0,8}"#, 0..6)
        ) {
            // The program name is split by other rules: give a plain one.
            let line = format!("helper {}", join(&args));
            let split = split(&line);
            prop_assert_eq!(&split[1..], args.as_slice());
        }
    }
}
