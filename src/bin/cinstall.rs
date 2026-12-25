use cargo::CliResult;

use cargo_c::cli::{main_cli, run_build, run_cargo_fallback, subcommand_install};
use cargo_c::install::cinstall;

fn main() -> CliResult {
    let subcommand = subcommand_install("cinstall", "Install the crate C-API");
    let mut app = main_cli().subcommand(subcommand);

    let args = app.clone().get_matches();

    let subcommand_args = match args.subcommand() {
        Some(("cinstall", args)) => args,
        Some((cmd, args)) => {
            return run_cargo_fallback(cmd, args);
        }
        _ => {
            // No subcommand provided.
            app.print_help()?;
            return Ok(());
        }
    };

    run_build(subcommand_args, "release", false, |ws, packages, _| {
        Ok(cinstall(ws, packages)?)
    })
}
