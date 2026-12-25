use cargo::CliResult;

use cargo_c::build::ctest;
use cargo_c::cli::{main_cli, run_build, run_cargo_fallback, subcommand_test};

fn main() -> CliResult {
    let subcommand = subcommand_test("ctest");

    let mut app = main_cli().subcommand(subcommand);

    let args = app.clone().get_matches();

    let subcommand_args = match args.subcommand() {
        Some(("ctest", args)) => args,
        Some((cmd, args)) => {
            return run_cargo_fallback(cmd, args);
        }
        _ => {
            // No subcommand provided.
            app.print_help()?;
            return Ok(());
        }
    };

    run_build(
        subcommand_args,
        "dev",
        true,
        |ws, packages, compile_opts| ctest(ws, subcommand_args, packages, compile_opts),
    )
}
