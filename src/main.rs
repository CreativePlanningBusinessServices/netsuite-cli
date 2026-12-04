use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    ExitCode::from(netsuite_cli::cli::cli_main().await)
}
