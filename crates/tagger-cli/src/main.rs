//! Command-line entry point. Subcommands (scan, lint, match, fix, ai, undo) arrive
//! with their phases. P0 only wires up the binary and argument parsing.

use clap::Parser;

/// Batch music tagging aligned with Navidrome's tagging guidelines.
#[derive(Debug, Parser)]
#[command(name = "taggertuned-cli", version, about)]
struct Cli {}

fn main() {
    let _cli = Cli::parse();
    println!(
        "taggertuned-cli {} (core {})",
        env!("CARGO_PKG_VERSION"),
        tagger_core::VERSION
    );
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }
}
