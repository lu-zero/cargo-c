use cargo_c::build::ctest;
use cargo_c::cli::*;
use cargo_c::install::cinstall;

use cargo::util::command_prelude::{flag, ArgMatchesExt};
use cargo::CliResult;

use clap::*;

fn main() -> CliResult {
    let cli_build = subcommand_build("build", "Build the crate C-API");
    let cli_install = subcommand_install("install", "Install the crate C-API");
    let cli_test = subcommand_test("test");

    let mut app = main_cli().subcommand(
        Command::new("capi")
            .allow_external_subcommands(true)
            .about("Build or install the crate C-API")
            .arg(flag("version", "Print version info and exit").short('V'))
            .subcommand(cli_build)
            .subcommand(cli_install)
            .subcommand(cli_test),
    );

    let args = app.clone().get_matches();

    if let Some(("capi", capi_args)) = args.subcommand() {
        if capi_args.flag("version") {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
    }

    let (cmd, subcommand_args, default_profile, build_tests) = match args.subcommand() {
        Some(("capi", args)) => match args.subcommand() {
            Some(("build", args)) => ("build", args, "dev", false),
            Some(("test", args)) => ("test", args, "dev", true),
            Some(("install", args)) => ("install", args, "release", false),
            Some((cmd, args)) => {
                return run_cargo_fallback(cmd, args);
            }
            _ => {
                // No subcommand provided.
                app.print_help()?;
                return Ok(());
            }
        },
        Some((cmd, args)) => {
            return run_cargo_fallback(cmd, args);
        }
        _ => {
            app.print_help()?;
            return Ok(());
        }
    };

    run_build(
        subcommand_args,
        default_profile,
        build_tests,
        |ws, packages, compile_opts| match cmd {
            "install" => Ok(cinstall(ws, packages)?),
            "test" => ctest(ws, subcommand_args, packages, compile_opts),
            _ => Ok(()),
        },
    )
}
