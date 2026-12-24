use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    fastlsp::update::remove_old_binary();
    match fastlsp::cli::run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}
