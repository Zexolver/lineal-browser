//! `lineal-brimstone`: Lineal built with the Brimstone JavaScript engine.

mod engine;

fn main() -> std::process::ExitCode {
    lineal::run_cli(Some(engine::ENGINE))
}
