use std::io::{self, Read};
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Args, Parser, Subcommand};
use laam::adapter::{self, TranslateRequest};
use laam::protect::{FallbackReason, translate_preserving_literals};
use laam::proxy::{self, ProxyConfig};

#[derive(Debug, Parser)]
#[command(name = "laam", about = "Translate prompts via pluggable adapters")]
struct Cli {
    /// Translation adapter to use
    #[arg(short, long, global = true, default_value = "google-translate")]
    adapter: String,

    /// Source language code (use "auto" for automatic detection)
    #[arg(short, long, global = true, default_value = "th")]
    source: String,

    /// Target language code
    #[arg(short, long, global = true, default_value = "en")]
    target: String,

    /// Fail with non-zero exit code instead of forwarding original text on error
    #[arg(long)]
    strict: bool,

    #[command(subcommand)]
    command: Option<Command>,

    /// Text to translate (reads from stdin if omitted)
    text: Option<String>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run a local HTTP proxy that translates Thai user prompts before forwarding to an LLM API
    Proxy(ProxyArgs),
}

#[derive(Debug, Args)]
struct ProxyArgs {
    /// Bind host (env: LAAM_PROXY_HOST, default: 127.0.0.1)
    #[arg(long)]
    host: Option<String>,

    /// Bind port (env: LAAM_PROXY_PORT, default: 41973)
    #[arg(short, long)]
    port: Option<u16>,

    /// Upstream LLM API base URL (env: LAAM_UPSTREAM_URL, default: https://api.anthropic.com)
    #[arg(short, long)]
    upstream: Option<String>,
}

fn print_line(text: &str) {
    println!("{}", text.strip_suffix('\n').unwrap_or(text));
}

#[tokio::main]
async fn main() -> ExitCode {
    let _ = dotenvy::dotenv();
    let cli = Cli::parse();

    let source = if cli.source.eq_ignore_ascii_case("auto") {
        None
    } else {
        Some(cli.source)
    };

    if let Some(Command::Proxy(args)) = cli.command {
        let translator: Arc<dyn adapter::Translator> = match adapter::create_by_name(&cli.adapter) {
            Ok(adapter) => Arc::from(adapter),
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
        };
        let config =
            match ProxyConfig::resolve(args.host, args.port, args.upstream, source, cli.target) {
                Ok(cfg) => cfg,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::FAILURE;
                }
            };
        if let Err(err) = proxy::serve(config, translator).await {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }

    let input = match cli.text {
        Some(text) => text,
        None => {
            let mut buf = String::new();
            if let Err(err) = io::stdin().read_to_string(&mut buf) {
                eprintln!("error reading stdin: {err}");
                return ExitCode::FAILURE;
            }
            buf
        }
    };

    let translator = match adapter::create_by_name(&cli.adapter) {
        Ok(adapter) => adapter,
        Err(err) => {
            if cli.strict {
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
            eprintln!("warning: {err}; forwarding original input");
            print_line(&input);
            return ExitCode::SUCCESS;
        }
    };

    let req = TranslateRequest::new(input, source, cli.target);
    let outcome = translate_preserving_literals(translator.as_ref(), &req).await;

    if let Some(reason) = outcome.fallback {
        let detail = match reason {
            FallbackReason::Adapter(msg) => msg,
            FallbackReason::Validation(err) => err.to_string(),
        };
        if cli.strict {
            eprintln!("error: {detail}");
            return ExitCode::FAILURE;
        }
        eprintln!("warning: {detail}; forwarding original input");
    }

    print_line(&outcome.text);
    ExitCode::SUCCESS
}
