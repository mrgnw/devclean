use clap::{Args, Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
    name = "devclean",
    version,
    about = "Clean build artifacts in development projects"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    #[command(flatten)]
    pub scan: ScanArgs,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    Init(InitArgs),
}

#[derive(Args, Debug, Clone, Default)]
pub struct ScanArgs {
    #[arg(long, value_name = "DIR", help = "Directory tree to scan")]
    pub root: Option<String>,

    #[arg(long, help = "Actually delete (skips dirs modified <24h)")]
    pub delete: bool,

    #[arg(long, help = "Delete even recently modified dirs")]
    pub force: bool,

    #[arg(long, help = "Only target projects inactive > N days")]
    pub stale: bool,

    #[arg(long, default_value_t = 14, help = "Stale threshold in days")]
    pub days: u64,

    #[arg(
        long = "type",
        value_name = "TYPE",
        help = "Filter: target, node_modules, venv, svelte-kit, wrangler, build, dist (can repeat)"
    )]
    pub types: Vec<String>,

    #[arg(
        long = "exclude-name",
        value_name = "NAME",
        help = "Skip directories by name while scanning, e.g. .stversions or _docks (can repeat)"
    )]
    pub exclude_names: Vec<String>,
}

#[derive(Args, Debug, Clone, Default)]
pub struct InitArgs {
    #[arg(long, value_name = "DIR", help = "Default scan directory to save")]
    pub root: Option<String>,

    #[arg(long, help = "Overwrite an existing default scan directory")]
    pub force: bool,

    #[arg(
        long,
        help = "Print the config path and current default scan directory"
    )]
    pub print: bool,

    #[arg(
        long = "exclude-name",
        value_name = "NAME",
        help = "Persist directory names to skip while scanning, e.g. .stversions or _docks (can repeat)"
    )]
    pub exclude_names: Vec<String>,
}
