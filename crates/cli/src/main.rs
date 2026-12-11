use std::{
    io::{self, IsTerminal, Write},
    process::ExitCode,
};

use clap::Parser;
use paperless_cli::{Cli, Command};

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    // Agent runners often merge stderr into the output they read, so progress stays off there
    // unless it is asked for.
    let show_progress =
        io::stderr().is_terminal() || matches!(&cli.command, Command::Ask(args) if args.progress);
    let mut on_progress = |label: &str| {
        if show_progress {
            eprintln!("… {label}");
        }
    };
    match paperless_cli::run(&cli, &mut on_progress).await {
        Ok(output) => {
            // A reader that stops early, such as `head`, closes the pipe; that is not a failure.
            let _ = writeln!(io::stdout().lock(), "{output}");
            ExitCode::SUCCESS
        }
        Err(failure) => {
            eprintln!("error: {failure}");
            if let Some(hint) = failure.hint() {
                eprintln!("{hint}");
            }
            ExitCode::from(failure.exit_code())
        }
    }
}
