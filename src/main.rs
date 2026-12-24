use anyhow::Result;
use clap::Parser;

use simit::cli::{Cli, Commands, DistAction, HooksAction, InitAction, OffloadAction};
use simit::commands;

fn main() {
    if let Err(err) = run() {
        if let Some(gate_exit) = err.downcast_ref::<simit::monorepo::GateExit>() {
            eprintln!("simit: {gate_exit}");
            std::process::exit(gate_exit.code());
        }
        if let Some(report_exit) =
            err.downcast_ref::<simit::ci_runtime::report_runner::ReportGateExit>()
        {
            eprintln!("simit: {report_exit}");
            std::process::exit(report_exit.code());
        }
        if let Some(test_exit) = err.downcast_ref::<commands::test::TestExit>() {
            std::process::exit(test_exit.code());
        }
        if let Some(command_exit) = err.downcast_ref::<commands::projects::CommandExit>() {
            eprintln!("simit: {command_exit}");
            std::process::exit(command_exit.code());
        }
        if let Some(verify_exit) = err.downcast_ref::<commands::release_verify::VerifyExit>() {
            std::process::exit(verify_exit.code());
        }
        if let Some(upgrade_exit) = err.downcast_ref::<commands::upgrade::UpgradeExit>() {
            eprintln!("simit: {upgrade_exit}");
            std::process::exit(upgrade_exit.code());
        }
        if let Some(offload_exit) =
            err.downcast_ref::<commands::offload_migrate::OffloadMigrateExit>()
        {
            eprintln!("simit: {offload_exit}");
            std::process::exit(offload_exit.code());
        }
        eprintln!("simit: {err:#}");
        let code = 1;
        std::process::exit(code);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    if matches!(&cli.command, Commands::Init(command) if matches!(command.action, InitAction::Ci(_) | InitAction::Flake(_)))
        && let Some(root) = simit::monorepo::find_root(&std::env::current_dir()?)?
    {
        std::env::set_current_dir(root)?;
    }
    match cli.command {
        #[cfg(feature = "runtime-admission-cli")]
        Commands::Runtime(command) => simit::runtime_admission::cli::run(command),
        Commands::Ci(command) => simit::ci_runtime::cli::run(command),
        Commands::Review(command) => simit::review::cli::finish(command),
        Commands::Commit(command) => commands::commit::run(command),
        Commands::Release(command) => commands::release::run(command),
        Commands::Init(command) => match command.action {
            InitAction::Ci(command) => commands::init_ci::run(*command),
            InitAction::Flake(command) => commands::init_flake::run(command),
            InitAction::Gitignore(command) => commands::init_gitignore::run(command),
            InitAction::HomebrewTap(command) => commands::init_homebrew_tap::run(command),
            InitAction::Chocolatey(command) => commands::init_chocolatey::run(*command),
            InitAction::ScoopBucket(command) => commands::init_scoop_bucket::run(command),
            InitAction::Aur(command) => commands::init_aur::run(command),
            InitAction::Copr(command) => commands::init_copr::run(command),
            InitAction::Apt(command) => commands::init_apt::run(command),
            InitAction::AptRepo(command) => commands::init_apt_repo::run(command),
            InitAction::Release(command) => commands::init_release::run(command),
        },
        Commands::Dist(command) => match command.action {
            DistAction::Homebrew(command) => commands::homebrew::run(command),
            DistAction::Chocolatey(command) => commands::chocolatey::run(command),
            DistAction::Scoop(command) => commands::scoop::run(command),
            DistAction::Winget(command) => commands::winget::run(command),
            DistAction::Windows(command) => commands::windows::run(command),
            DistAction::Aur(command) => commands::aur::run(command),
            DistAction::Copr(command) => commands::copr::run(command),
            DistAction::Apt(command) => commands::apt::run(command),
        },
        Commands::Changelog(command) => commands::changelog::run(command),
        Commands::Binstall(command) => commands::binstall::run(command),
        Commands::Hooks(command) => match command.action {
            HooksAction::Install(command) => commands::hooks::install(command),
        },
        Commands::Config(command) => commands::config::run(command),
        Commands::Test(command) => commands::test::run(command),
        Commands::Projects(command) => commands::projects::run(command),
        Commands::Monorepo(command) => simit::monorepo::run(command),
        Commands::Upgrade(command) => commands::upgrade::run(command),
        Commands::Offload(command) => match command.action {
            OffloadAction::Migrate(command) => commands::offload_migrate::run(&command),
        },
        Commands::Completions(command) => commands::completions::run(command),
        Commands::Man(command) => commands::man::run(command),
    }
}
