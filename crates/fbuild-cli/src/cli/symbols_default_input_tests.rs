//! `fbuild symbols` reads its report root from the positional `<input>`, which
//! defaults to `.` so the command works from a project root with no argument,
//! like `fbuild build` (FastLED/fbuild#2660).

use super::args::{Cli, Commands};
use clap::Parser;

#[test]
fn symbols_without_an_input_reports_on_the_current_directory() {
    // FastLED/fbuild#2660: a missing `<input>` must not be a clap usage error.
    // `fbuild symbols` is the command a human and a CI gate both run from the
    // project root, and `fbuild build` already works with no argument, so the
    // positional defaults to `.` instead of failing.
    let cli = Cli::try_parse_from(["fbuild", "symbols"]).expect("parse");
    match cli.command {
        Some(Commands::Symbols {
            input, output_dir, ..
        }) => {
            assert_eq!(input, ".");
            assert!(output_dir.is_none());
        }
        _ => panic!("expected Commands::Symbols"),
    }

    // A flag where the positional used to be required still parses: the
    // default must not swallow the next token.
    let with_flag = Cli::try_parse_from(["fbuild", "symbols", "--no-graph"]).expect("parse");
    match with_flag.command {
        Some(Commands::Symbols {
            input, no_graph, ..
        }) => {
            assert_eq!(input, ".");
            assert!(no_graph);
        }
        _ => panic!("expected Commands::Symbols"),
    }

    // An explicit input keeps winning, and so does the `fbuild <dir> symbols`
    // rewrite, so the default is only a fallback.
    let explicit = Cli::try_parse_from(["fbuild", "symbols", "other/proj"]).expect("parse");
    match explicit.command {
        Some(Commands::Symbols { input, .. }) => assert_eq!(input, "other/proj"),
        _ => panic!("expected Commands::Symbols"),
    }
}
