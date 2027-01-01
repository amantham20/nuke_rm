//! nuke: a safer, faster, and more user-friendly alternative to rm.

mod app;
mod cli;
mod config;
mod delete;
mod filter;
mod paths;
mod scan;
mod trash;
mod ui;
mod units;

use std::process::ExitCode;

use clap::CommandFactory;

use crate::{
    app::Outcome,
    cli::Cli,
    ui::{complain, say},
};

const BANNER: &str = r#"
         _ ._  _ , _ ._
        (_   (    )_  .__)
      ( (  (    )    )  ) _)
     (__ (_(_ . _ )_)__)
           |  |  |
           |  |  |
           |  |  |
           \  |  /
            \ | /
             \|/
              V  <-- (The Incoming Delivery)

                 __
                / _)  - "Is it getting hot in here?"
       _.----._/ /
      /         /
   __/ (  | (  |
  /__.-'|_|--|_|

Developed by Aman Dhruva Thamminana
Feedback: thammina@msu.edu
Contribute: https://github.com/amantham20/nuke_rm
"#;

fn main() -> ExitCode {
    let cli = Cli::from_env();

    if cli.version {
        say!(
            "nuke {} - A Safer rm Alternative",
            env!("CARGO_PKG_VERSION")
        );
        say!("{BANNER}");
        say!(
            "  commit: {}",
            option_env!("NUKE_COMMIT").unwrap_or("unknown")
        );
        say!(
            "  date:   {}",
            option_env!("NUKE_DATE").unwrap_or("unknown")
        );
        return ExitCode::SUCCESS;
    }

    let action = &cli.action;
    let has_action =
        action.show_trash || action.restore.is_some() || action.cleanup_trash || action.empty_trash;
    if cli.targets.is_empty() && !has_action {
        say!("{}", Cli::command().render_help());
        return ExitCode::SUCCESS;
    }

    match app::run(&cli) {
        Ok(Outcome::Done) => ExitCode::SUCCESS,
        Ok(Outcome::Incomplete) => ExitCode::FAILURE,
        Err(e) => {
            complain!("Error: {e:#}");
            ExitCode::FAILURE
        }
    }
}
