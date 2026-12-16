use qbridge::{VERSION, app, config::Config, logging::Logging};
use std::path::PathBuf;
use tracing_subscriber::util::SubscriberInitExt;

fn main() {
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
    if check {
        match Config::load(&config_path).and_then(|config| config.validate_with_mappings()) {
            Ok(_) => println!("configuration is valid"),
            Err(error) => {
                eprintln!("configuration error: {error}");
                std::process::exit(1);
            }
        }
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|error| {
            eprintln!("cannot start async runtime: {error}");
            std::process::exit(1);
        });
    if healthcheck {
        if let Err(error) = runtime.block_on(app::healthcheck(&config_path)) {
            eprintln!("healthcheck failed: {error}");
            std::process::exit(1);
        }
        return;
    }
    let (logging, subscriber) = Logging::new();
    subscriber.init();
    if let Err(error) = runtime.block_on(app::run_with_logging(config_path, logging)) {
        eprintln!("qbridge stopped: {error}");
        std::process::exit(1);
    }
}
