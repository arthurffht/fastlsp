use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    fastlsp::update::remove_old_binary();
    match fastlsp::cli::run().await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {}", err.user_message());
            ExitCode::FAILURE
        }
    }
}
