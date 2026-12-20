use clap::Parser;
use umr_cli::Cli;

fn main() {
    let cli = Cli::parse();
    std::process::exit(umr_cli::run(cli));
}
