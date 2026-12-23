mod logging;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, bail};
use clap::builder::{OsStringValueParser, TypedValueParser};
use clap::{Args, Parser, Subcommand};
use rumzic::{app, mumble, scan, web};

const DEFAULT_SERVER: &str = "localhost:64738";
const DEFAULT_WEB: &str = "127.0.0.1:8080";
const DEFAULT_USERNAME: &str = "rumzic";

/// A music bot for Mumble servers. Options are also read from the environment and a .env file.
#[derive(Parser)]
#[command(version, args_conflicts_with_subcommands = true)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    run: RunArgs,
}

#[derive(Subcommand)]
enum Command {
    /// Connect to a server and wait for commands (default)
    Run(RunArgs),
    /// Create or update the database of local tracks. Safe to use while the bot is running.
    Scan(ScanArgs),
}

#[derive(Args)]
struct RunArgs {
    /// Address of the Mumble server
    #[arg(long, env = "MUMZIC_SERVER", default_value = DEFAULT_SERVER)]
    server: String,
    #[arg(long, env = "MUMZIC_USER", default_value = DEFAULT_USERNAME)]
    username: String,
    /// Server password, or the user's one. Prefer the environment variable, as other users can see arguments.
    #[arg(long, env = "MUMZIC_PASSWORD", hide_env_values = true)]
    password: Option<String>,
    /// Client certificate (PEM)
    #[arg(long, env = "MUMZIC_CERTIFICATE", value_parser = path_parser())]
    certificate: Option<PathBuf>,
    /// Key of the client certificate (PEM), unless it's in the same file
    #[arg(long, env = "MUMZIC_KEY", value_parser = path_parser())]
    key: Option<PathBuf>,
    /// Accept any server certificate
    #[arg(long, env = "MUMZIC_INSECURE", value_parser = clap::builder::FalseyValueParser::new(), num_args = 0..=1,
          require_equals = true, default_value = "false", default_missing_value = "true")]
    insecure: bool,
    /// Only accept the server certificate with this SHA-256 fingerprint
    #[arg(long, env = "MUMZIC_CERT_SHA256")]
    cert_sha256: Option<String>,
    /// Where config.db and playlists are kept
    #[arg(long, env = "MUMZIC_DATA_DIR", default_value = ".", value_parser = path_parser())]
    data_dir: PathBuf,
    /// Database of local tracks [default: the one in config.db, ./media.db]
    #[arg(long, env = "MUMZIC_MEDIA_DB", value_parser = path_parser())]
    media_db: Option<PathBuf>,
    /// List of allowed URLs
    #[arg(long, env = "MUMZIC_WHITELIST", default_value = "whitelist.txt", value_parser = path_parser())]
    whitelist: PathBuf,
    /// Address of the web interface, empty to disable it
    #[arg(long, env = "MUMZIC_WEB", default_value = DEFAULT_WEB)]
    web: String,
    /// Password for the web interface. Prefer the environment variable, as other users can see arguments.
    #[arg(long, env = "MUMZIC_WEB_PASSWORD", hide_env_values = true)]
    web_password: Option<String>,
    /// Host name under which the web interface may be used without a password, such as that of a reverse proxy
    #[arg(long, env = "MUMZIC_WEB_HOST", value_parser = parse_host)]
    web_host: Option<String>,
}

#[derive(Args)]
struct ScanArgs {
    /// Directory to search for music
    root: PathBuf,
    /// Database to create or update
    #[arg(long, env = "MUMZIC_MEDIA_DB", default_value = "media.db", value_parser = path_parser())]
    db: PathBuf,
    /// Remove this from the beginning of paths. With /mnt, /mnt/Music becomes /Music
    #[arg(long, default_value = "")]
    trim: String,
    /// Add this to the beginning of paths. With /nas, /Music becomes /nas/Music
    #[arg(long, default_value = "")]
    prefix: String,
}

fn main() -> ExitCode {
    let dotenv = dotenvy::dotenv();
    let _log = logging::init();
    match dotenv {
        Err(error) if !error.not_found() => tracing::warn!("ignoring .env: {error}"),
        _ => {}
    }

    let cli = Cli::parse();
    let result = match cli.command {
        Some(Command::Scan(args)) => scan(args),
        Some(Command::Run(args)) => run(args),
        None => run(cli.run),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("{error:#}");
            ExitCode::FAILURE
        }
    }
}

/// Docker passes variables without a value as empty ones
fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.is_empty())
}

fn non_empty_path(value: Option<PathBuf>) -> Option<PathBuf> {
    value.filter(|value| value != Path::new(""))
}

fn path_or(value: PathBuf, default: &str) -> PathBuf {
    non_empty_path(Some(value)).unwrap_or_else(|| default.into())
}

/// Unlike the default one this accepts empty paths, which are handled later.
fn path_parser() -> impl TypedValueParser<Value = PathBuf> {
    OsStringValueParser::new().map(PathBuf::from)
}

fn run(args: RunArgs) -> anyhow::Result<()> {
    let verification = match non_empty(args.cert_sha256) {
        Some(fingerprint) => mumble::Verification::Pinned(parse_fingerprint(&fingerprint)?),
        None if args.insecure => mumble::Verification::Insecure,
        None => mumble::Verification::System,
    };
    let options = app::Options {
        connection: mumble::Options {
            server: non_empty(Some(args.server)).unwrap_or_else(|| DEFAULT_SERVER.into()),
            username: non_empty(Some(args.username)).unwrap_or_else(|| DEFAULT_USERNAME.into()),
            password: non_empty(args.password),
            certificate: non_empty_path(args.certificate),
            key: non_empty_path(args.key),
            verification,
        },
        data_dir: path_or(args.data_dir, "."),
        media_db: non_empty_path(args.media_db),
        whitelist: path_or(args.whitelist, "whitelist.txt"),
        web: non_empty(Some(args.web)).map(|address| web::Options {
            address,
            password: non_empty(args.web_password),
            host: non_empty(args.web_host),
        }),
    };
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(app::run(options));
    // Don't wait for lookups or artwork which nobody is interested in anymore
    runtime.shutdown_background();
    result
}

fn parse_host(text: &str) -> Result<String, String> {
    if text.contains(['/', ':']) {
        return Err("only the name is needed, without https:// or a port".into());
    }
    Ok(text.into())
}

fn parse_fingerprint(text: &str) -> anyhow::Result<[u8; 32]> {
    let digits: Vec<u8> = text
        .chars()
        .filter(|c| !matches!(c, ':' | ' '))
        .map(|c| c.to_digit(16).map(|digit| digit as u8))
        .collect::<Option<_>>()
        .context("the certificate fingerprint must be hexadecimal")?;
    if digits.len() != 64 {
        bail!("the certificate fingerprint must be a SHA-256 hash with 64 digits");
    }
    Ok(std::array::from_fn(|i| digits[i * 2] << 4 | digits[i * 2 + 1]))
}

fn scan(args: ScanArgs) -> anyhow::Result<()> {
    let options = scan::Options {
        root: args.root,
        db: path_or(args.db, "media.db"),
        trim: args.trim,
        prefix: args.prefix,
        save_interval: Some(scan::SAVE_INTERVAL),
    };
    let summary = scan::run(&options, &mut |line| println!("{line}"))?;
    println!(
        "Added: {} Completed: {} Error: {} Removed: {} Total: {}",
        summary.added, summary.completed, summary.errors, summary.removed, summary.total
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        assert_eq!(parse_host("music.example").unwrap(), "music.example");
        assert_eq!(parse_host("").unwrap(), "");
        assert!(parse_host("https://music.example").is_err());
        assert!(parse_host("music.example:443").is_err());
    }

    #[test]
    fn fingerprints() {
        let plain = "00ff".repeat(16);
        let expected: [u8; 32] = std::array::from_fn(|i| if i % 2 == 0 { 0 } else { 255 });
        assert_eq!(parse_fingerprint(&plain).unwrap(), expected);
        let colons = vec!["00:FF"; 16].join(":");
        assert_eq!(parse_fingerprint(&colons).unwrap(), expected);
        assert!(parse_fingerprint("00ff").is_err());
        assert!(parse_fingerprint(&"0g".repeat(32)).is_err());
        assert!(parse_fingerprint(&"é".repeat(64)).is_err());
    }

    #[test]
    fn command_line() {
        use clap::CommandFactory;
        Cli::command().debug_assert();

        assert!(Cli::parse_from(["rumzic", "--insecure"]).run.insecure);
        assert!(!Cli::parse_from(["rumzic"]).run.insecure);
        let Some(Command::Run(args)) = Cli::parse_from(["rumzic", "run", "--server", "example.com"]).command else {
            panic!("expected run");
        };
        assert_eq!(args.server, "example.com");
        let Some(Command::Scan(args)) = Cli::parse_from(["rumzic", "scan", "--trim", "/mnt", "/mnt/Music"]).command
        else {
            panic!("expected scan");
        };
        let empty = Cli::parse_from(["rumzic", "--data-dir", "", "--media-db", ""]).run;
        assert_eq!(path_or(empty.data_dir, "."), PathBuf::from("."));
        assert_eq!(non_empty_path(empty.media_db), None);
        assert_eq!((args.trim.as_str(), args.root), ("/mnt", PathBuf::from("/mnt/Music")));
    }
}
