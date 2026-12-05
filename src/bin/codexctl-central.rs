use clap::{Parser, Subcommand};
use codexctl::central;
use std::{net::SocketAddr, path::PathBuf};

#[derive(Parser)]
#[command(about = "Server-owned Codex credentials with company SSO and user isolation")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Administer the one shared machine credential for non-interactive jobs.
    ServiceAccount {
        #[command(subcommand)]
        command: ServiceAccountCommand,
    },
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    SuperviseLogin {
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        key_file: PathBuf,
        #[arg(long)]
        codex_bin: PathBuf,
    },
    /// Initialize an empty multi-user server. No account credentials are required.
    Setup {
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        key_file: PathBuf,
    },
    /// List users, or enable or disable an SSO user. Requires server filesystem access.
    Users {
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        key_file: Option<PathBuf>,
        #[arg(long)]
        user: Option<String>,
        #[arg(long, conflicts_with = "disable")]
        enable: bool,
        #[arg(long, conflicts_with = "enable")]
        disable: bool,
    },
    /// Restore the Codex provider that was selected before account-server use.
    Disconnect,
    /// Register a server account alias for ordinary codexctl use.
    Connect {
        #[arg(long)]
        alias: String,
        #[arg(long)]
        server: String,
        #[arg(long)]
        token_file: PathBuf,
    },
    /// Migrate credentials into a new encrypted account-server vault. Stop existing refresh owners first.
    Init {
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        key_file: PathBuf,
        #[arg(long)]
        auth: PathBuf,
        #[arg(long)]
        alias: String,
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        user: String,
    },
    /// Register a device and write its new secret to a private file.
    Register {
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        key_file: Option<PathBuf>,
        #[arg(long)]
        device: String,
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        user: String,
        #[arg(long)]
        token_file: PathBuf,
    },
    /// Revoke future account-server access. Already-issued access tokens remain valid until expiry.
    Revoke {
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        key_file: Option<PathBuf>,
        #[arg(long)]
        tenant: Option<String>,
        #[arg(long)]
        device: String,
    },
    /// Apply central PostgreSQL schema migrations when PostgreSQL storage is enabled.
    Migrate {
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        key_file: PathBuf,
        /// Confirm every pre-migration refresh owner exited and its credentials settled.
        #[arg(long)]
        confirm_legacy_owners_settled: bool,
    },
    /// Copy local file state into the configured PostgreSQL store once.
    Backfill {
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        key_file: PathBuf,
        /// Use the co-signed, time-limited B33 attempt-5 staging scan exception.
        #[arg(long, value_enum)]
        scan_exception: Option<central::storage::BackfillScanException>,
    },
    /// Serve the account API behind a private HTTPS ingress.
    Serve {
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        key_file: PathBuf,
        #[arg(long, default_value = "127.0.0.1:8787")]
        listen: SocketAddr,
        #[arg(long, default_value = "codex")]
        codex_bin: PathBuf,
        #[arg(long)]
        read_only: bool,
        /// HTTPS origin served by the private ingress. Required for managed mode.
        #[arg(long)]
        public_url: Option<String>,
        /// Company OIDC configuration. Required for a network listener.
        #[arg(long)]
        sso_config: Option<PathBuf>,
        /// A separate private bearer credential for monitoring only.
        #[arg(long)]
        metrics_token_file: Option<PathBuf>,
    },
    /// Run one prompt through a local App Server with centrally supplied authentication.
    Run {
        #[arg(long)]
        server: String,
        #[arg(long)]
        token_file: PathBuf,
        #[arg(long, default_value = "codex")]
        codex_bin: PathBuf,
        #[arg(long, default_value = "gpt-6.2-sol")]
        model: String,
        prompt: String,
    },
}

#[derive(Subcommand)]
enum ServiceAccountCommand {
    /// Issue or rotate the shared token for an existing enabled company user.
    Issue {
        /// Company-user ID from `codexctl-central users`.
        user: String,
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        key_file: PathBuf,
    },
}

// Native children use Linux PR_SET_PDEATHSIG, which follows the spawning thread.
// Spawn directly on this long-lived main thread, never in spawn_blocking.
#[tokio::main(flavor = "current_thread")]
async fn main() {
    let cli = Cli::parse();
    if let Commands::Connect {
        alias,
        server,
        token_file,
    } = &cli.command
    {
        let result = std::thread::scope(|scope| {
            scope
                .spawn(|| central::native::connect(alias, server, token_file))
                .join()
                .expect("connection worker panicked")
        });
        if let Err(error) = result {
            eprintln!("{error}");
            std::process::exit(1);
        }
        return;
    }
    #[cfg(target_os = "linux")]
    let supervising = matches!(&cli.command, Commands::SuperviseLogin { .. });
    let result = execute(cli).await;
    if let Err(error) = result {
        #[cfg(target_os = "linux")]
        if supervising {
            let detail: String = format!("{error:#}").chars().take(4096).collect();
            eprintln!(
                "{}",
                serde_json::json!({"operation":"login_polling","stage":"settlement","reason":"relogin_failed","error":detail})
            );
        } else {
            eprintln!("{error}");
        }
        #[cfg(not(target_os = "linux"))]
        eprintln!("{error}");
        std::process::exit(1);
    }
}

async fn execute(cli: Cli) -> anyhow::Result<()> {
    if !matches!(
        &cli.command,
        Commands::Migrate { .. } | Commands::Backfill { .. }
    ) && matches!(
        central::storage::StoreMode::from_env()?,
        central::storage::StoreMode::Dual
    ) {
        anyhow::bail!(
            "dual runtime is migration-only; administration and serving support file or postgres mode"
        );
    }
    match cli.command {
        Commands::ServiceAccount {
            command:
                ServiceAccountCommand::Issue {
                    user,
                    state,
                    key_file,
                },
        } => {
            let token = central::service_account::issue(&state, &key_file, &user).await?;
            println!("{token}");
        }
        #[cfg(target_os = "linux")]
        Commands::SuperviseLogin {
            state,
            key_file,
            codex_bin,
        } => central::supervise_login(&state, &key_file, &codex_bin).await?,
        Commands::Setup { state, key_file } => central::managed::setup(&state, &key_file)?,
        Commands::Users {
            state,
            key_file,
            user,
            enable,
            disable,
        } => {
            let postgres_mode = matches!(
                central::storage::StoreMode::from_env()?,
                central::storage::StoreMode::Postgres
            );
            let central_key = if postgres_mode {
                Some(key_file.as_deref().ok_or_else(|| {
                    anyhow::anyhow!("--key-file is required for users in postgres mode")
                })?)
            } else {
                None
            };
            if enable || disable {
                let id = user
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("--user required"))?;
                if let Some(key_file) = central_key {
                    central::managed::set_user_central(&state, key_file, id, enable).await?;
                } else {
                    central::managed::set_user(&state, id, enable)?;
                }
            } else {
                let users = if let Some(key_file) = central_key {
                    central::managed::list_users_central(&state, key_file).await?
                } else {
                    central::managed::users(&state)?
                };
                for user in users {
                    println!(
                        "{} {} {}",
                        user.id,
                        user.email,
                        if user.enabled { "enabled" } else { "disabled" }
                    );
                }
            }
        }
        Commands::Disconnect => central::native::deactivate()?,
        Commands::Connect { .. } => unreachable!("handled before async dispatch"),
        Commands::Init {
            state,
            key_file,
            auth,
            alias,
            tenant,
            user,
        } => central::init(&state, &key_file, &auth, &alias, &tenant, &user)?,
        Commands::Register {
            state,
            key_file,
            device,
            tenant,
            user,
            token_file,
        } => {
            if matches!(
                central::storage::StoreMode::from_env()?,
                central::storage::StoreMode::Postgres
            ) {
                let key_file = key_file.ok_or_else(|| {
                    anyhow::anyhow!("--key-file is required for register in postgres mode")
                })?;
                central::register_central(&state, &key_file, &device, &tenant, &user, &token_file)
                    .await?
            } else {
                central::register(&state, &device, &tenant, &user, &token_file)?
            }
        }
        Commands::Revoke {
            state,
            key_file,
            tenant,
            device,
        } => {
            if matches!(
                central::storage::StoreMode::from_env()?,
                central::storage::StoreMode::Postgres
            ) {
                let key_file = key_file.ok_or_else(|| {
                    anyhow::anyhow!("--key-file is required for revoke in postgres mode")
                })?;
                central::revoke_central(
                    &state,
                    &key_file,
                    tenant.as_deref().ok_or_else(|| {
                        anyhow::anyhow!("--tenant is required for revoke in postgres mode")
                    })?,
                    &device,
                )
                .await?
            } else {
                central::revoke(&state, &device)?
            }
        }
        Commands::Migrate {
            state,
            key_file,
            confirm_legacy_owners_settled,
        } => {
            let store = central::storage::CentralStore::from_env(&state, &key_file).await?;
            if confirm_legacy_owners_settled && store.mode() == central::storage::StoreMode::File {
                anyhow::bail!("legacy lease handoff requires PostgreSQL");
            }
            store.migrate().await?;
            if confirm_legacy_owners_settled {
                let released = store.confirm_legacy_owners_settled().await?;
                println!("{}", serde_json::json!({"legacyLeasesReleased":released}));
            }
        }
        Commands::Backfill {
            state,
            key_file,
            scan_exception,
        } => {
            let Some(scan_exception) = scan_exception else {
                anyhow::bail!("backfill requires explicit --scan-exception authorization");
            };
            let store = central::storage::CentralStore::from_env(&state, &key_file)
                .await
                .inspect_err(|_| {
                    eprintln!(
                        "{}",
                        serde_json::json!({"operation":"backfill","stage":"open_store","reason":"failed"})
                    );
                })?;
            let counts = store
                .backfill(&state, &key_file, Some(scan_exception))
                .await?;
            println!("{}", serde_json::to_string(&counts)?);
        }
        Commands::Serve {
            state,
            key_file,
            listen,
            codex_bin,
            read_only,
            public_url,
            sso_config,
            metrics_token_file,
        } => {
            if state.join("users.json").exists() {
                central::managed::serve(
                    &state,
                    &key_file,
                    listen,
                    &codex_bin,
                    read_only,
                    public_url
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("managed server requires --public-url"))?,
                    sso_config.as_deref(),
                    metrics_token_file.as_deref(),
                )
                .await?;
            } else {
                if public_url.is_some() || sso_config.is_some() || metrics_token_file.is_some() {
                    anyhow::bail!("run setup before managed server use");
                }
                central::serve(&state, &key_file, listen, &codex_bin, read_only).await?;
            }
        }
        Commands::Run {
            server,
            token_file,
            codex_bin,
            model,
            prompt,
        } => {
            let response = central::run_client(
                &server,
                &token_file,
                &codex_bin,
                &std::env::current_dir()?,
                &model,
                &prompt,
            )
            .await?;
            println!("{response}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Cli, Commands, Parser};

    #[test]
    fn run_defaults_to_gpt_6_2_sol_when_model_is_omitted() {
        let cli = Cli::parse_from([
            "codexctl-central",
            "run",
            "--server",
            "https://central.example",
            "--token-file",
            "device.token",
            "Reply OK",
        ]);
        let Commands::Run { model, .. } = cli.command else {
            panic!("expected the run command");
        };
        assert_eq!(model, "gpt-6.2-sol");
    }
}
