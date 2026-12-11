use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Build Debian packages from APT sources",
    subcommand_negates_reqs = true,
    args_conflicts_with_subcommands = false
)]
pub struct Cli {
    #[arg(long, value_name = "PACKAGE", conflicts_with = "all")]
    pub rebuild: Option<String>,
    #[arg(long)]
    pub all: bool,
    #[arg(long, global = true)]
    pub native: bool,
    #[arg(short, long, global = true)]
    pub parallel: bool,
    /// Show live package stages, command output and timings in milliseconds.
    #[arg(short, long, global = true)]
    pub verbose: bool,
    /// Build and cache required development packages from source.
    #[arg(long, global = true)]
    pub dev: bool,
    #[command(subcommand)]
    pub command: Option<Action>,
}

#[derive(Debug, Subcommand)]
pub enum Action {
    /// Build and install packages and their missing dependencies.
    Install {
        #[arg(value_name = "PACKAGE", required = true, num_args = 1.., value_delimiter = ',')]
        packages: Vec<String>,
    },
    /// Remove an installed package after checking its APT removal plan.
    Remove { package: String },
    /// Build upgrades selected by APT.
    Upgrade,
}

impl Cli {
    pub fn parse_checked() -> Self {
        let cli = Self::parse();
        if cli.command.is_some() && (cli.all || cli.rebuild.is_some()) {
            use clap::CommandFactory;
            Self::command()
                .error(
                    clap::error::ErrorKind::ArgumentConflict,
                    "use a single build or removal action",
                )
                .exit();
        }
        if cli.command.is_none() && !cli.all && cli.rebuild.is_none() {
            use clap::CommandFactory;
            Self::command()
                .error(
                    clap::error::ErrorKind::MissingRequiredArgument,
                    "choose install, remove, upgrade, --rebuild, or --all",
                )
                .exit();
        }
        if matches!(cli.command, Some(Action::Remove { .. }))
            && (cli.native || cli.parallel || cli.dev)
        {
            use clap::CommandFactory;
            Self::command()
                .error(
                    clap::error::ErrorKind::ArgumentConflict,
                    "remove does not build packages",
                )
                .exit();
        }
        cli
    }
}
