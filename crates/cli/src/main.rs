use clap::Parser;

/// Client for Shunya, a centralised version control system.
#[derive(Parser)]
#[command(name = "shunya", version)]
struct Cli {}

fn main() {
    Cli::parse();
}
