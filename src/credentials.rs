use std::{env, str::FromStr as _};

use anyhow::{Context as _, Result, bail};
use polymarket_client_sdk_v2::{
    POLYGON, PRIVATE_KEY_VAR,
    auth::{ExposeSecret as _, LocalSigner, Signer as _},
    clob::{Client, Config},
};

const DEFAULT_CLOB_API_URL: &str = "https://clob.polymarket.com";

/// Creates nonce-0 CLOB credentials or derives the existing credentials.
/// Only dotenv-compatible credential lines are written to stdout.
pub async fn print_clob_credentials() -> Result<()> {
    let private_key = env::var(PRIVATE_KEY_VAR).with_context(|| {
        format!(
            "{PRIVATE_KEY_VAR} is missing; copy .env.example to .env and set your wallet private key"
        )
    })?;
    let private_key = private_key.trim();
    if private_key.is_empty() || private_key.contains("replace_with") {
        bail!("{PRIVATE_KEY_VAR} still contains the placeholder value");
    }

    let signer = LocalSigner::from_str(private_key)
        .context("POLYMARKET_PRIVATE_KEY is not a valid EVM private key")?
        .with_chain_id(Some(POLYGON));
    let host = env::var("CLOB_API_URL").unwrap_or_else(|_| DEFAULT_CLOB_API_URL.to_owned());
    let client = Client::new(&host, Config::default()).context("creating the CLOB client")?;

    eprintln!(
        "Creating or deriving nonce-0 CLOB credentials for {} via {host}...",
        signer.address()
    );
    let credentials = client
        .create_or_derive_api_key(&signer, None)
        .await
        .context("Polymarket rejected the create/derive credentials request")?;

    println!("CLOB_API_KEY={}", credentials.key());
    println!("CLOB_SECRET={}", credentials.secret().expose_secret());
    println!(
        "CLOB_PASS_PHRASE={}",
        credentials.passphrase().expose_secret()
    );
    eprintln!("Credentials printed to stdout. Treat all three values as secrets.");

    Ok(())
}
