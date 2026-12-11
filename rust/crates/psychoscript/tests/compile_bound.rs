//! A program nested past what the parser is given stack for (`MAX_COMPILE_LEVELS`) is refused before it is parsed,
//! and a regular expression literal is checked when its program compiles, not compiled.

#![cfg(feature = "compiler")]

use psychoscript::{DiagnosticKind, Runtime};

/// The parser recurses once a level and has no guard, so each of these took stack and time by its depth to parse
/// (one of them compiled, the others were refused once parsed). Wide is not deep: as many tokens side by side
/// compile as before, and so does a regular expression literal, in time by its length.
#[test]
fn a_program_nested_past_the_bound_is_refused_unparsed() {
    let n = 80_000;
    for (name, code) in [
        ("brackets left open", "[".repeat(n)),
        ("parentheses", "(".repeat(n) + "1" + &")".repeat(n)),
        ("prefix operators", "!".repeat(n) + "1"),
        ("blocks", "{".repeat(n) + &"}".repeat(n)),
        ("template substitutions", "`${".repeat(n)),
    ] {
        let err = Runtime::make().compile(&code).unwrap_err();
        assert_eq!(err.kind, DiagnosticKind::ParseError, "{name}");
        assert!(
            err.message_lossy().contains("nested too deeply"),
            "{name}: {}",
            err.message_lossy()
        );
    }
    // The literal has names, which each group after them copied (minutes for these), and more loops than the regex
    // compiler takes: its program compiles all the same, since no run has yet set a limit to what a compile costs.
    let names: String = (0..3_000).map(|i| format!("(?<n{i}>.)")).collect();
    let literal = format!("/{names}{}{}/", "()".repeat(15_000), "a*".repeat(n));
    for code in [format!("[{}]", "1,".repeat(n)), "x;".repeat(n), literal] {
        assert!(Runtime::make().compile(&code).is_ok());
    }
}
