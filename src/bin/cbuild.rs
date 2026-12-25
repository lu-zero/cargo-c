use cargo::CliResult;

use cargo_c::cli::{main_cli, run_build, run_cargo_fallback, subcommand_build};

fn main() -> CliResult {
    let subcommand = subcommand_build("cbuild", "Build the crate C-API");
    let mut app = main_cli().subcommand(subcommand);

    let args = app.clone().get_matches();

    let subcommand_args = match args.subcommand() {
        Some(("cbuild", args)) => args,
        Some((cmd, args)) => {
            return run_cargo_fallback(cmd, args);
        }
        _ => {
            // No subcommand provided.
            app.print_help()?;
            return Ok(());
        }
    };

    run_build(subcommand_args, "dev", false, |_, _, _| Ok(()))
}
