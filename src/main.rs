use anyhow::Result;
use clap::Parser;
use uat::agent::AgentHost;
use uat::config::{Cli, Config};

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let jsonl = cli.jsonl;
    if jsonl && cli.execute.is_none() {
        anyhow::bail!("`--jsonl` requires `-x`");
    }
    if !cli.image.is_empty() && cli.execute.is_none() {
        anyhow::bail!("`--image` requires `-x`");
    }
    let image_paths = cli.image.clone();
    if matches!(
        &cli.command,
        Some(uat::config::Subcommand::Allocator { .. })
            | Some(uat::config::Subcommand::Executor { .. })
            | Some(uat::config::Subcommand::Token { .. })
    ) {
        if let Err(error) = uat::remote::cli::run(&cli).await {
            eprintln!("{}", serde_json::json!({"error": format!("{error:#}")}));
            std::process::exit(1);
        }
        return Ok(());
    }
    if let Some(uat::config::Subcommand::Docs { topic }) = &cli.command {
        print!("{}", uat::builtins::docs_output(topic.as_deref())?);
        return Ok(());
    }
    let models = match &cli.command {
        Some(uat::config::Subcommand::Models { all }) => Some(*all),
        _ => None,
    };
    let serve = match &cli.command {
        Some(uat::config::Subcommand::Serve { listen, public_url }) => {
            Some((listen.clone(), public_url.clone()))
        }
        _ => None,
    };
    let acp = matches!(&cli.command, Some(uat::config::Subcommand::Acp));
    let mcp_auth = match &cli.command {
        Some(uat::config::Subcommand::Mcp {
            command:
                uat::config::McpCommand::Auth {
                    server,
                    redirect_uri,
                },
        }) => Some((server.clone(), redirect_uri.clone())),
        _ => None,
    };
    if models.is_some() && cli.execute.is_some() {
        anyhow::bail!("`models` cannot be combined with --execute");
    }
    if serve.is_some() && cli.execute.is_some() {
        anyhow::bail!("`serve` cannot be combined with --execute");
    }
    if mcp_auth.is_some() && cli.execute.is_some() {
        anyhow::bail!("`mcp auth` cannot be combined with --execute");
    }
    if acp && cli.execute.is_some() {
        anyhow::bail!("`acp` cannot be combined with --execute");
    }
    if acp && serve.is_some() {
        anyhow::bail!("`acp` cannot be combined with `serve`");
    }
    let execute_prompt =
        uat::execute::read_prompt(cli.execute.as_deref(), !image_paths.is_empty()).await?;
    let config = Config::load(cli).await?;
    if let Some((server, redirect_uri)) = mcp_auth {
        return uat::builtins::authorize_oauth(&config, &server, redirect_uri).await;
    }
    if let Some(all) = models {
        if let Some(warning) = config.refresh_catalog_for_cli().await {
            eprintln!("warning: {warning}");
        }
        let listing = config.model_listing(all).await;
        if listing.is_empty() {
            eprintln!(
                "no runnable models: configure a provider credential (see `uat --help`), \
or pass --all to list every catalog model"
            );
        }
        print!("{listing}");
        return Ok(());
    }
    let host = AgentHost::new(
        config.manager.clone(),
        config.environment.clone(),
        config.catalog.clone(),
        config.cwd.clone(),
    )
    .await?;
    if acp {
        return uat::acp::run(host, config).await;
    }
    if let Some((listen, public_url)) = serve {
        return uat::serve::serve(host, config, &listen, public_url.as_deref()).await;
    }
    if let Some(prompt) = execute_prompt {
        let images = uat::execute::read_images(&image_paths).await?;
        let prompt = uat::execute::prompt_with_images(prompt, images);
        return uat::execute::run(&host, &config, &prompt, jsonl).await;
    }
    uat::repl::run(&host, &config).await
}
