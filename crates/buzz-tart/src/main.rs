use std::path::PathBuf;

use buzz_tart::{run, run_guest_proxy, run_toolshim_noop_server, LaunchPlan, SandboxConfig};
use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(
    name = "buzz-tart",
    about = "Run or inspect a Tart-isolated Goose agent for Buzz"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Validate configuration and print a redacted launch contract.
    Plan {
        /// Outside-the-VM YAML configuration.
        #[arg(long)]
        config: PathBuf,
        /// Plan output format.
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },
    /// Execute the configured inference path against an existing running Tart VM.
    Run {
        /// Outside-the-VM YAML configuration.
        #[arg(long)]
        config: PathBuf,
    },
    /// Internal: proxy guest ACP stdio to the authenticated host bridge.
    GuestProxy,
    /// Internal: satisfy Goose's no-tool toolshim path without a second model.
    ToolshimNoop {
        /// Loopback TCP port inside the Tart guest.
        #[arg(long)]
        port: u16,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
}

fn main() {
    if let Err(error) = main_result() {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

fn main_result() -> Result<(), Box<dyn std::error::Error>> {
    match Cli::parse().command {
        Command::Plan { config, format } => {
            let config = SandboxConfig::load(config)?;
            let plan = LaunchPlan::build(&config);
            match format {
                OutputFormat::Text => print!("{}", plan.render_text()),
                OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&plan)?),
            }
            Ok(())
        }
        Command::Run { config } => {
            let config = SandboxConfig::load(config)?;
            let status = run(&config)?;
            if status.success() {
                Ok(())
            } else {
                Err(format!("Tart guest Goose exited with {status}").into())
            }
        }
        Command::GuestProxy => {
            run_guest_proxy()?;
            Ok(())
        }
        Command::ToolshimNoop { port } => {
            run_toolshim_noop_server(port)?;
            Ok(())
        }
    }
}
