use qbridge::{VERSION, app, config::Config, logging::Logging};
use std::path::PathBuf;
use tracing_subscriber::util::SubscriberInitExt;

#[tokio::main]
async fn main() {
    let mut config_path = PathBuf::from("qbridge.toml");
    let mut check = false;
    let mut healthcheck = false;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--config" => {
                let Some(path) = arguments.next() else {
                    eprintln!("--config requires a path");
                    std::process::exit(2);
                };
                config_path = PathBuf::from(path);
            }
            "--check" => check = true,
            "--healthcheck" => healthcheck = true,
            "--version" | "-V" => {
                println!("qbridge {VERSION}");
                return;
            }
            "--help" | "-h" => {
                println!("usage: qbridge [--config PATH] [--check] [--healthcheck] [--version]");
                return;
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }
    if check && healthcheck {
        eprintln!("--check and --healthcheck cannot be used together");
        std::process::exit(2);
    }
    if healthcheck {
        if let Err(error) = app::healthcheck(&config_path).await {
            eprintln!("healthcheck failed: {error}");
            std::process::exit(1);
        }
        return;
    }
    if check {
        match Config::load(&config_path)
            .and_then(|config| config.resolve())
            .and_then(|resolved| {
                qbridge::store::CustomMappings::load(&resolved.mapping_file, resolved.self_id)
                    .map_err(|error| qbridge::config::Error::Invalid(error.to_string()))
            }) {
            Ok(_) => println!("configuration is valid"),
            Err(error) => {
                eprintln!("configuration error: {error}");
                std::process::exit(1);
            }
        }
        return;
    }
    let (logging, subscriber) = Logging::new();
    subscriber.init();
    if let Err(error) = app::run_with_logging(config_path, logging).await {
        eprintln!("qbridge stopped: {error}");
        std::process::exit(1);
    }
}
