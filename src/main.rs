//! The `lineal` program: the library plus whichever JavaScript engine this build was given.

fn main() -> std::process::ExitCode {
    lineal::run_cli(lineal::js::builtin())
}
