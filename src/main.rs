use std::io::Read;
use std::net::IpAddr;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use mailcom_bridge::api::{ApiError, Client, Endpoints};
use mailcom_bridge::bridge::Bridge;
use mailcom_bridge::credentials::{self, AuthFile, Secrets};
use mailcom_bridge::store::{self, Store};
use mailcom_bridge::sync::Options;
use mailcom_bridge::two_factor::SetupKey;
use mailcom_bridge::{imap, probe, smtp};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tracing::info;
use tracing_subscriber::EnvFilter;

const PASSWORD_VARIABLE: &str = "MAILCOM_BRIDGE_PASS";

/// IMAP and SMTP bridge for mail.com
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Show more detail (never includes passwords, tokens or mail contents)
    #[arg(long, global = true)]
    debug: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Log in to mail.com and create the bridge password for your mail client
    Auth {
        /// Your mail.com address
        address: String,
        /// Read the mail.com password from standard input instead of asking
        #[arg(long)]
        password_stdin: bool,
        /// Replace existing credentials; the old bridge password stops working
        #[arg(long)]
        replace: bool,
    },
    /// Run the servers for your mail client and keep the local copy up to date
    Serve {
        /// Address to listen on; only addresses of this computer are allowed
        #[arg(long, default_value = "127.0.0.1")]
        host: IpAddr,
        #[arg(long, default_value_t = 1144)]
        imap_port: u16,
        #[arg(long, default_value_t = 1026)]
        smtp_port: u16,
    },
    /// Log in and show the folders with their message counts
    Status,
    /// Test the connection to mail.com; without options, only reading
    Probe {
        /// Also test an unread mail that you pick from a list
        #[arg(long)]
        unread: bool,
        /// Test changing and moving with the newest mail in your folder "Some test"
        #[arg(long, conflicts_with = "unread")]
        write: bool,
        /// Test saving a draft and sending one mail to this address
        #[arg(long, value_name = "ADDRESS", conflicts_with_all = ["unread", "write"])]
        send: Option<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let level = if cli.debug {
        "mailcom_bridge=debug"
    } else {
        "mailcom_bridge=info"
    };
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new(level))
        .with_writer(std::io::stderr)
        .init();
    match cli.command {
        Command::Auth {
            address,
            password_stdin,
            replace,
        } => auth(address, password_stdin, replace).await,
        Command::Serve {
            host,
            imap_port,
            smtp_port,
        } => serve(host, imap_port, smtp_port).await,
        Command::Status => {
            probe::show_folders(&unlocked_client()?.0.folders().await?);
            Ok(())
        }
        Command::Probe {
            unread,
            write,
            send,
        } => {
            let (client, account) = unlocked_client()?;
            match send {
                Some(to) => probe::sending(&client, &account, &to, probe::PAUSE).await,
                None if write => probe::changing(&client, probe::PAUSE).await,
                None => probe::reading(&client, unread).await,
            }
        }
    }
}

async fn auth(address: String, password_stdin: bool, replace: bool) -> Result<()> {
    let path = credentials::default_path()?;
    if path.exists() && !replace {
        bail!(
            "{} already exists; add --replace to overwrite it",
            path.display()
        );
    }
    if !address.contains('@') {
        bail!("please give the full email address");
    }
    let password = if password_stdin {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        text.trim_end_matches(['\r', '\n']).to_owned()
    } else {
        rpassword::prompt_password("mail.com password: ")?
    };
    if password.is_empty() {
        bail!("the password is empty");
    }

    let mut secrets = Secrets::from(password.as_str());
    let log_in = async |secrets: &Secrets| {
        let client = Client::new(Endpoints::default(), address.clone(), secrets.clone());
        client.folders().await
    };
    let mut result = log_in(&secrets).await;
    if matches!(result, Err(ApiError::CodeNeeded)) {
        println!(
            "
This account uses two-factor authentication. The bridge has to log in by itself, so
it needs the setup key that your authenticator app got from mail.com: the text that
\"Copy code\" under the QR code gives you. It is stored encrypted, like the password.
"
        );
        let key = rpassword::prompt_password("Setup key: ")?;
        secrets.setup_key = Some(SetupKey::parse(&key).context("nothing was saved")?);
        result = log_in(&secrets).await;
    }
    let folders = result.context("nothing was saved")?;
    let (file, bridge_password) = AuthFile::create(&address, &secrets)?;
    file.save(&path)?;

    probe::show_folders(&folders);
    println!("\nLogin works. Bridge password, shown only this once:\n\n    {bridge_password}\n");
    println!("Use it instead of your mail.com password in Thunderbird.");
    Ok(())
}

async fn serve(host: IpAddr, imap_port: u16, smtp_port: u16) -> Result<()> {
    if !host.is_loopback() {
        bail!("{host} is reachable from other computers, but the connection is not encrypted");
    }
    let auth = AuthFile::load(&credentials::default_path()?)?;
    let dir = store::default_dir(&auth.username)?;
    let store = Store::open(&dir)?;
    let listen = async |port: u16| {
        TcpListener::bind((host, port))
            .await
            .with_context(|| format!("cannot listen on {host}:{port}"))
    };
    let (imap_listener, smtp_listener) = (listen(imap_port).await?, listen(smtp_port).await?);
    let bridge = Arc::new(Bridge::new(
        auth,
        store,
        Endpoints::default(),
        Options::default(),
    ));
    info!(
        "IMAP on {host}:{imap_port}, SMTP on {host}:{smtp_port}, mail is kept in {}",
        dir.display()
    );
    match std::env::var(PASSWORD_VARIABLE) {
        Ok(password) if bridge.unlock(&password) => {}
        Ok(_) => bail!("{PASSWORD_VARIABLE} is not the right bridge password"),
        Err(_) => info!("syncing starts once your mail client logs in"),
    }
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        result = imap::serve(imap_listener, bridge.clone()) => result?,
        result = smtp::serve(smtp_listener, bridge) => result?,
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
    info!("stopping");
    Ok(())
}

/// Asks for the bridge password. Returns the address of the account as well.
fn unlocked_client() -> Result<(Client, String)> {
    let file = AuthFile::load(&credentials::default_path()?)?;
    let bridge_password = match std::env::var(PASSWORD_VARIABLE) {
        Ok(password) => password,
        Err(_) => rpassword::prompt_password("Bridge password: ")?,
    };
    let Some(secrets) = file.unlock(&bridge_password) else {
        bail!("wrong bridge password");
    };
    let client = Client::new(Endpoints::default(), file.username.clone(), secrets);
    Ok((client, file.username))
}
