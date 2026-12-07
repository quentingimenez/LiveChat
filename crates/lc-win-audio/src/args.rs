//! Windows command line quoting: `ShellExecuteExW` takes the arguments as
//! one string, which the child splits back with the MSVC rules (the rules
//! of `CommandLineToArgvW` and of Rust's `std::env::args`).

/// One argument, quoted when it needs to be.
pub fn quote(arg: &str) -> String {
    let plain = !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\u{b}', '"']);
    if plain {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len().saturating_add(2));
    out.push('"');
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => backslashes = backslashes.saturating_add(1),
            '"' => {
                // Backslashes before a quote are doubled, then the quote is
                // escaped.
                push_backslashes(&mut out, backslashes.saturating_mul(2).saturating_add(1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                push_backslashes(&mut out, backslashes);
                out.push(c);
                backslashes = 0;
            }
        }
    }
    // Backslashes before the closing quote are doubled.
    push_backslashes(&mut out, backslashes.saturating_mul(2));
    out.push('"');
    out
}

/// The arguments as one command line (without the program name).
pub fn join(args: &[String]) -> String {
    args.iter()
        .map(|arg| quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

fn push_backslashes(out: &mut String, count: usize) {
    out.extend(std::iter::repeat_n('\\', count));
}
